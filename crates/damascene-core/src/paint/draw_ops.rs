//! Tree → [`DrawOp`] resolution.
//!
//! Walks the laid-out [`El`] tree and emits a flat [`Vec<DrawOp>`] in
//! paint order. Each visual fact resolves to a `Quad` (bound to a stock
//! or custom shader, with uniforms packed) or a `GlyphRun`.
//!
//! State styling lands here on the CPU side. Hover lightens / press
//! darkens / ring fade come from the eased envelope amounts in each
//! node's animation record in `UiState`, written by
//! [`UiState::tick_visual_animations`] in the prior pass. What this
//! module computes are the deltas: lerp the build-time colours toward
//! the state-modulated ones by the envelope amount. Disabled and
//! loading are not paint-time states: `.disabled()` / `.loading()`
//! bake their treatment into the `El` at build time.

use crate::ir::*;
use crate::palette::Palette;
use crate::shader::*;
use crate::state::{EnvelopeKind, UiState};
use crate::text::atlas::RunStyle;
use crate::text::metrics as text_metrics;
use crate::theme::Theme;
use crate::tokens;
use crate::tree::*;
use crate::widgets::text_area::{TEXT_AREA_CARET_LAYER, TEXT_AREA_SELECTION_LAYER};

/// Painted em size (logical px) below which a text op is skipped
/// entirely — the glyphs are a sub-pixel smear at this scale, and the
/// shaping + packing they'd cost is pure waste. Reached only under
/// extreme `viewport()` zoom-out.
const MIN_PAINTED_TEXT_PX: f32 = 1.0;

/// On-screen size (logical px) below which a whole confined subtree is
/// skipped during op emission: both dimensions under half a pixel
/// cannot contribute visible coverage.
const SUBPIXEL_SKIP_PX: f32 = 0.5;

/// Walk the laid-out tree and emit draw ops in paint order.
pub fn draw_ops(root: &El, ui_state: &UiState) -> Vec<DrawOp> {
    draw_ops_with_theme(root, ui_state, &Theme::default())
}

/// Walk the laid-out tree and emit draw ops using a caller-supplied theme.
pub fn draw_ops_with_theme(root: &El, ui_state: &UiState, theme: &Theme) -> Vec<DrawOp> {
    let mut stats = DrawOpsStats::default();
    draw_ops_with_theme_and_stats(root, ui_state, theme, &mut stats)
}

#[derive(Clone, Debug, Default)]
pub struct DrawOpsStats {
    pub culled_text_ops: u64,
    /// Tightest `El::redraw_within` deadline among nodes the walk saw
    /// as paintable (non-degenerate rect, on-viewport, inside the clip
    /// chain). Replaces the former dedicated whole-tree
    /// `visit_redraw_within` pass — this walk already has each node's
    /// rect and clip in hand.
    pub redraw_within: Option<std::time::Duration>,
    /// The window rect for the redraw-within visibility test; seeded
    /// from the root's computed rect at walk start (layout stores the
    /// viewport there). Input, not output — lives here only to avoid
    /// widening `push_node`'s already-long parameter list.
    redraw_viewport: Rect,
    /// Nearest scatter point under the cursor this pass, surfaced to the app
    /// next build via [`BuildCx::hovered_scene_point`]. `None` when no hovered
    /// scene point was picked.
    ///
    /// [`BuildCx::hovered_scene_point`]: crate::event::BuildCx::hovered_scene_point
    pub hovered_scene_point: Option<crate::scene::ScenePointPick>,
    /// Cursor distance² of `hovered_scene_point`, used to keep the global
    /// nearest across marks/scenes during the walk. Meaningless when
    /// `hovered_scene_point` is `None`.
    hovered_dist2: f32,
}

impl DrawOpsStats {
    /// Record a hovered-point candidate at cursor distance² `d2`, keeping the
    /// nearest seen this pass.
    fn consider_pick(&mut self, d2: f32, pick: crate::scene::ScenePointPick) {
        if self.hovered_scene_point.is_none() || d2 < self.hovered_dist2 {
            self.hovered_dist2 = d2;
            self.hovered_scene_point = Some(pick);
        }
    }
}

/// Walk the laid-out tree and emit draw ops, reporting cheap culling
/// decisions made before expensive text measurement.
pub fn draw_ops_with_theme_and_stats(
    root: &El,
    ui_state: &UiState,
    theme: &Theme,
    stats: &mut DrawOpsStats,
) -> Vec<DrawOp> {
    let mut out = Vec::new();
    stats.redraw_viewport = root.computed_rect;
    push_node(
        root,
        ui_state,
        theme,
        &mut out,
        None,
        PaintXf::IDENTITY,
        1.0,
        1.0,
        1.0,
        0.0,
        0.0,
        0.0,
        false,
        1.0,
        stats,
    );
    resolve_palette(&mut out, theme.palette());
    out
}

/// Replace every `Color` in `ops` with its palette-resolved version.
///
/// This is the single chokepoint where token names become rgba: the
/// per-node passes write `Color` values straight from `tokens::*`
/// (preserving the `token: Some(name)` metadata), then this pass walks
/// every emitted [`DrawOp`] and rewrites each color through
/// [`Palette::resolve`]. Token names survive resolution, so shader
/// manifest / tree-dump / lint output still see `fill=card` rather
/// than rgba bytes.
pub fn resolve_palette(ops: &mut [DrawOp], palette: &Palette) {
    for op in ops {
        match op {
            DrawOp::Quad { uniforms, .. } => {
                resolve_uniform_block(uniforms, palette);
            }
            DrawOp::GlyphRun { color, .. } => {
                *color = palette.resolve(*color);
            }
            DrawOp::AttributedText { runs, .. } => {
                for (_, style) in runs {
                    style.color = palette.resolve(style.color);
                    if let Some(bg) = &mut style.bg {
                        *bg = palette.resolve(*bg);
                    }
                }
            }
            DrawOp::Icon { color, .. } => {
                *color = palette.resolve(*color);
            }
            DrawOp::Image { tint, .. } => {
                if let Some(t) = tint {
                    *t = palette.resolve(*t);
                }
            }
            DrawOp::AppTexture { .. } => {}
            // Scene colours (materials, grid, lights) live behind the
            // scene's `Arc` and are converted to the working space by the
            // backend at render time. Palette-token resolution for themed
            // scene colours is a later refinement (plan); no-op here.
            DrawOp::Scene3D { .. } => {}
            DrawOp::Vector {
                asset, render_mode, ..
            } => {
                *render_mode = render_mode.resolved_palette(palette);
                if matches!(render_mode, crate::vector::VectorRenderMode::Painted) {
                    *asset = std::sync::Arc::new(asset.resolved_palette(palette));
                }
            }
            DrawOp::BackdropSnapshot => {}
        }
    }
}

fn resolve_uniform_block(uniforms: &mut UniformBlock, palette: &Palette) {
    let keys: Vec<&'static str> = uniforms
        .iter()
        .filter_map(|(k, v)| matches!(v, UniformValue::Color(_)).then_some(*k))
        .collect();
    for k in keys {
        if let Some(UniformValue::Color(c)) = uniforms.get(k).copied() {
            uniforms.insert(k, UniformValue::Color(palette.resolve(c)));
        }
    }
}

// Recursion threads nine "inherited from parent" paint values
// (scissor, translate, opacity and the disabled share of it, focus /
// hover / press envelopes from the nearest focusable ancestor, the
// *strict* nearest-focusable-ancestor's combined subtree-interaction
// envelope used by `hover_alpha`, plus the `:focus-within`
// ring-claimed flag) and the four shared references (node, ui_state,
// theme, out accumulator).
// The explicit signature documents the dataflow more clearly than a
// bundling struct would.
#[allow(clippy::too_many_arguments)]
fn push_node(
    n: &El,
    ui_state: &UiState,
    theme: &Theme,
    out: &mut Vec<DrawOp>,
    inherited_scissor: Option<Rect>,
    inherited_xf: PaintXf,
    inherited_opacity: f32,
    // How far the disabled ancestors of this node have already faded
    // it — the part of `inherited_opacity` that `.disabled()` put
    // there; `1.0` under no disabled ancestor. Disabled is a state,
    // not a stack of fades: a disabled control inside a disabled row
    // is drawn at the one strength, so its own fade joins this one by
    // `min` rather than multiplying into a quarter.
    inherited_disabled_fade: f32,
    inherited_focus_envelope: f32,
    inherited_hover_envelope: f32,
    inherited_press_envelope: f32,
    inherited_interaction_envelope: f32,
    // True when a `focus_within` ancestor claimed the focus ring for
    // this subtree (CSS `:focus-within`): the flagged ancestor paints
    // ONE ring around the group, so a focused descendant suppresses its
    // own ring paint. Only the ring uniforms are suppressed — the focus
    // envelope itself still cascades (caret fade, `dim_fill`
    // saturation). A nested flagged node ignores the inherited flag for
    // its own group ring: the nearest flagged ancestor of the focused
    // node claims (its envelope is the only one the tick raises).
    ring_claimed: bool,
    // Uniform scale factor from enclosing `viewport()` zoom(s). Layout
    // already baked the zoom into descendant *rects*; this carries the
    // same factor for the per-node *scalar* visuals (font size, padding,
    // radius, stroke, shadow, paint overflow) so chrome scales with the
    // zoom instead of staying at base size. `1.0` outside any viewport.
    content_scale: f32,
    stats: &mut DrawOpsStats,
) {
    let computed = n.computed_rect;
    // Sub-pixel subtree gate: when a deep viewport zoom-out shrinks a
    // node's final on-screen rect below a logical pixel in *both*
    // dimensions, nothing inside it can produce visible pixels — skip
    // the whole subtree's op emission. Gated on layout confinement so
    // subtrees that intentionally paint outside their rect (translate,
    // scale, shadow, paint/hit overflow, virtualized lists) are never
    // skipped; the confinement walk only runs on already-tiny subtrees,
    // so it costs less than emitting them. Hit-testing is unaffected
    // (the snapshot tree keeps the nodes).
    if computed.w * inherited_xf.s < SUBPIXEL_SKIP_PX
        && computed.h * inherited_xf.s < SUBPIXEL_SKIP_PX
        && (computed.w > 0.0 || computed.h > 0.0)
        && n.translate == (0.0, 0.0)
        && crate::layout::subtree_is_layout_confined(n)
    {
        return;
    }
    // Envelope entries only ever exist for the node classes the
    // animation tick tracks (see `anim::tick`): probing for any other
    // node is a guaranteed miss, and each probe allocates its key
    // string. Mirror the tick's conditions so the overwhelmingly
    // common plain node skips all six probes.
    // (A focusable viewport is the exception to the chrome exclusion:
    // it tracks the focus-ring envelope alone — #144 — so it probes.)
    let has_state_envelopes = n.key.is_some()
        && !n.no_hover
        && (!matches!(n.kind, Kind::Scrim | Kind::Viewport) || n.focusable);
    let tracks_subtree_envelopes = n.is_interaction_region() || n.hover_alpha.is_some();
    // One lookup for all of the node's envelope amounts, and none for
    // a node of no tracked class.
    let envelopes = if has_state_envelopes || n.focus_within || tracks_subtree_envelopes {
        ui_state.animation.envelopes(&n.computed_id)
    } else {
        [0.0; EnvelopeKind::COUNT]
    };
    let envelope = |kind: EnvelopeKind| envelopes[kind.index()];
    let (hover_amount, press_amount, focus_ring_alpha) = if has_state_envelopes {
        (
            envelope(EnvelopeKind::Hover),
            envelope(EnvelopeKind::Press),
            envelope(EnvelopeKind::FocusRing),
        )
    } else if n.focus_within {
        // `:focus-within` chrome is usually unkeyed, so it misses the
        // keyed-interactive probe above — but the tick tracks a
        // FocusRing envelope on it (see `anim::tick`) for the group
        // ring. Hover / press stay untracked.
        (0.0, 0.0, envelope(EnvelopeKind::FocusRing))
    } else {
        (0.0, 0.0, 0.0)
    };
    // A disabled node stays the hover target so its `NotAllowed`
    // cursor can show, and answers the pointer with nothing else: no
    // hover fill fading in under a control that cannot be used.
    let (hover_amount, press_amount) = if n.is_disabled() {
        (0.0, 0.0)
    } else {
        (hover_amount, press_amount)
    };
    // Who paints a ring from this node's envelope: a `focus_within`
    // node always may (its envelope only rises while it is the
    // nearest-flagged claimant); a focusable node may unless a flagged
    // ancestor claimed the ring for the group.
    let paints_focus_ring =
        focus_ring_alpha > 0.0 && (n.focus_within || (n.focusable && !ring_claimed));

    // `state_follows_interactive_ancestor` borrows the nearest
    // focusable ancestor's hover / press envelopes for paint. The
    // hit-test only ever lands on the focusable container above, so
    // child elements (slider thumb, etc.) never receive their own
    // envelope — without this, hover / press are dead on those
    // children.
    let (effective_hover, effective_press) = if n.state_follows_interactive_ancestor {
        (inherited_hover_envelope, inherited_press_envelope)
    } else {
        (hover_amount, press_amount)
    };

    let (fill, stroke, text_color, weight) =
        apply_state(n, effective_hover, effective_press, theme.palette());

    // `translate` and `scale` are subtree-inheriting (CSS `transform`
    // semantics): descendants paint through the accumulated ancestor
    // transform — offsets add, scales compose about the scaling node's
    // transformed centre. `opacity` cascades multiplicatively via
    // `inherited_opacity`. Layout rects are untouched by any of this.
    let xf = inherited_xf.enter(n);
    // Nodes flagged with `alpha_follows_focused_ancestor` fade with
    // their nearest focusable ancestor's focus envelope. The flag is
    // layout-neutral; we just multiply the ancestor's envelope into
    // this node's paint opacity, and the existing alpha modulation in
    // `opaque(...)` propagates that to fill / stroke / text colors.
    let focus_alpha_mul = if n.alpha_follows_focused_ancestor {
        inherited_focus_envelope
    } else {
        1.0
    };
    // Caret blink: nodes flagged `blink_when_focused` are additionally
    // multiplied by the runtime's caret-blink alpha. Composes with the
    // focus envelope above so the caret bar fades in on focus, then
    // settles into the on/off cycle while focus stays.
    let blink_alpha_mul = if n.blink_when_focused {
        // No activity recorded yet → caret stays solid. This keeps
        // headless / pre-event tests deterministic without forcing
        // them to drive the animation tick.
        if ui_state.caret.activity_at.is_some() {
            ui_state.caret.blink_alpha
        } else {
            1.0
        }
    } else {
        1.0
    };
    // Subtree interaction envelope for this node: max of the hover,
    // focus, and press envelopes covering "is the active target this
    // node or any descendant?". Tracked only on nodes that consume it
    // (focusable nodes plus `hover_alpha` consumers); other nodes read
    // back as `0.0` and don't contribute. Used immediately for
    // `hover_alpha` and below to update the cascade for descendants.
    let self_interaction_envelope = if tracks_subtree_envelopes {
        envelope(EnvelopeKind::SubtreeHover)
            .max(envelope(EnvelopeKind::SubtreePress))
            .max(envelope(EnvelopeKind::SubtreeFocus))
    } else {
        // The tick only tracks subtree envelopes on those two node
        // classes; everything else reads back 0.0 by construction.
        0.0
    };
    // `hover_alpha` lerps the node's drawn alpha between `rest` and
    // `peak` along the **subtree interaction envelope of the
    // surrounding interaction region** — `max` of the nearest
    // focusable ancestor's subtree envelope (cascaded as
    // `inherited_interaction_envelope`) and this node's own subtree
    // envelope when the consumer is itself focusable / a hover_alpha
    // wrapper.
    //
    // The ancestor half handles the close-×-on-tab pattern: the close
    // is below a focusable tab; when the tab (or anything inside it)
    // is the hot target, the tab's subtree envelope rises and the
    // close fades in. The self half handles the action-pill pattern:
    // a non-focusable wrapper carrying `hover_alpha` whose own
    // descendants are the hot target — the wrapper's own subtree
    // envelope captures that case directly.
    //
    // Distinct from the per-node `Hover` / `Press` / `FocusRing`
    // envelopes used by `apply_state` (single-target visuals like
    // hover-lighten) and from `inherited_hover_envelope` /
    // `inherited_press_envelope` (the per-node envelope cascade for
    // `state_follows_interactive_ancestor`). Three independent
    // mechanisms, each answering a different question:
    //   - "is this node the hot target?" → per-node envelopes
    //   - "is the slider's focusable container hot?" → per-node
    //     cascade (state_follows_interactive_ancestor)
    //   - "is anything in the surrounding interaction region hot?" →
    //     subtree-interaction cascade (hover_alpha)
    let hover_alpha_mul = match n.hover_alpha {
        Some(cfg) => {
            let combined = inherited_interaction_envelope.max(self_interaction_envelope);
            cfg.rest + (cfg.peak - cfg.rest) * combined
        }
        None => 1.0,
    };
    // `.disabled()` lowered `n.opacity` to the disabled strength.
    // Under a disabled ancestor that fade is already in
    // `inherited_opacity`; this node contributes only what takes the
    // pair down to the lower of the two.
    //
    // `n.opacity` holds the disabled fade and any authored opacity as
    // one number, so the join cannot tell them apart: an opacity the
    // author put on a disabled node under a disabled ancestor joins
    // by `min` too instead of multiplying, and that node is drawn up
    // to twice as strong as an enabled sibling with the same authored
    // opacity. Opacities of 0 and 1 — a hidden indicator, an
    // ordinary control — are exact.
    let (own_opacity, child_disabled_fade) = if n.is_disabled() {
        let joined = inherited_disabled_fade.min(n.opacity);
        let own = if inherited_disabled_fade > 0.0 {
            joined / inherited_disabled_fade
        } else {
            1.0
        };
        (own, joined)
    } else {
        (n.opacity, inherited_disabled_fade)
    };
    let opacity =
        inherited_opacity * own_opacity * focus_alpha_mul * blink_alpha_mul * hover_alpha_mul;
    // Children inherit the *immediate* focusable ancestor's envelope.
    // When this node is itself focusable, its envelope replaces the
    // inherited one; otherwise the inherited value passes through.
    // Hover / press follow the same rule so opt-in descendants can
    // borrow their interactive ancestor's state envelopes (see
    // `state_follows_interactive_ancestor`).
    let child_focus_envelope = if n.focusable {
        focus_ring_alpha
    } else {
        inherited_focus_envelope
    };
    let child_hover_envelope = if n.focusable {
        hover_amount
    } else {
        inherited_hover_envelope
    };
    let child_press_envelope = if n.focusable {
        press_amount
    } else {
        inherited_press_envelope
    };
    // The interaction-envelope cascade replaces at focusable nodes:
    // descendants of a focusable container read *that* container's
    // subtree envelope, not the grandparent's. `hover_alpha` consumers
    // OR-merge with their own (via `self_interaction_envelope` above)
    // so a focusable consumer like an `icon_button` close-× still
    // sees its parent tab's envelope through this cascade. A focusable
    // `viewport()` is not a region — the cascade passes through it.
    let child_interaction_envelope = if n.is_interaction_region() {
        self_interaction_envelope
    } else {
        inherited_interaction_envelope
    };

    let translated_rect = xf.map_rect(computed);
    if let Some(d) = n.redraw_within
        && computed.w > 0.0
        && computed.h > 0.0
        && computed.intersect(stats.redraw_viewport).is_some()
        && rect_visible_in_scissor(translated_rect, inherited_scissor)
    {
        stats.redraw_within = Some(stats.redraw_within.map_or(d, |prev| prev.min(d)));
    }
    // The layout rect, post translate + scale, is the visual boundary the
    // SDF and clip both anchor to. `painted_rect` extends it by
    // `paint_overflow` so the quad has room to draw focus rings, drop
    // shadows, and other halos *outside* the layout box without
    // affecting sibling positions. Drop shadow auto-widens the band
    // (per-side max with explicit `paint_overflow`) so `.shadow(s)`
    // works without every shadow-using widget remembering to set
    // `paint_overflow` separately. The stock-shader branch resolves the
    // *effective* shadow (post-theme) before computing `painted_rect`,
    // since surface roles can rewrite the shadow uniform.
    // `xf` already carries this node's own `scale` (and every
    // ancestor's), so `translated_rect` IS the scaled paint rect.
    let inner_painted_rect = translated_rect;
    // Per-node scalar visuals scaled by the enclosing viewport zoom
    // *and* the paint transform's scale, so chrome (font, padding,
    // radius, stroke, shadow) tracks both the viewport zoom and any
    // animated subtree scale. At `paint_scale == 1.0` these equal the
    // raw fields (the common case). Rects are NOT re-scaled here —
    // layout baked the viewport zoom in, and `xf` mapped the rest.
    let paint_scale = xf.s * content_scale;
    let painted_font_size = n.font_size * paint_scale;
    // Content inset = padding ⊕ per-side border widths (see
    // `El::content_inset`): text / icon / image / vector content sits
    // inside the border band, mirroring layout's content rect.
    let painted_inset = n.content_inset().scaled(paint_scale);
    let painted_radius = n.radius.scaled(paint_scale);
    let painted_paint_overflow = n.paint_overflow.scaled(paint_scale);
    let painted_stroke_width = n.stroke_width * paint_scale;
    let painted_shadow = n.shadow * paint_scale;
    // Children of a `viewport()` inherit its zoom on top of any outer
    // viewport scale; everything else passes the inherited factor through.
    let child_content_scale = match &n.viewport {
        Some(_) => content_scale * ui_state.viewport_view(&n.computed_id).zoom,
        None => content_scale,
    };

    // Clip uses the layout rect, not the overflowed painted rect:
    // `clip()` is about constraining descendants to the layout box, not
    // about whether this element's own paint can spill into its
    // overflow band. The node's own surface quads below are therefore
    // pushed with `inherited_scissor` (CSS `overflow` clips content,
    // never the element's own border or box-shadow); `own_scissor`
    // applies to text, images, and children.
    //
    // `clip_margin` opens that box outward for descendants' paint (CSS
    // `overflow-clip-margin`) — room for a focus ring on a control
    // flush against the clip. See `El::clip_outset`.
    //
    // A clip collapsed to nothing on either axis stays shut: the
    // margin is room around a box that exists, and reopening it would
    // show a sliver of the content a zero-height pane is hiding.
    let own_scissor = if n.clip {
        let collapsed = inner_painted_rect.w <= 0.0 || inner_painted_rect.h <= 0.0;
        let clip_rect = if collapsed {
            inner_painted_rect
        } else {
            inner_painted_rect.outset(n.clip_outset().scaled(paint_scale))
        };
        intersect_scissor(inherited_scissor, clip_rect)
    } else {
        inherited_scissor
    };

    if matches!(
        n.kind,
        Kind::Custom(TEXT_AREA_SELECTION_LAYER) | Kind::Custom(TEXT_AREA_CARET_LAYER)
    ) {
        push_text_area_editor_overlay(
            n,
            ui_state,
            theme,
            out,
            inner_painted_rect,
            own_scissor,
            opacity,
            inherited_focus_envelope,
            painted_font_size,
            weight,
        );
    }

    // Surface paint. Either a custom shader override, or the implicit
    // `stock::rounded_rect` driven by the El's fill/stroke/radius/shadow.
    if let Some(custom) = &n.shader_override {
        // Custom shaders manage their own paint extent; we only honor
        // explicit `paint_overflow` here. They may pack a shadow into
        // their own uniform name, which we can't introspect.
        let painted_rect = inner_painted_rect.outset(painted_paint_overflow);
        let mut uniforms = custom.uniforms.clone();
        uniforms.insert("inner_rect", inner_rect_uniform(inner_painted_rect));
        insert_opacity(&mut uniforms, opacity);
        out.push(DrawOp::Quad {
            id: n.computed_id.clone(),
            rect: painted_rect,
            scissor: inherited_scissor,
            shader: custom.handle,
            uniforms,
        });
    } else if fill.is_some()
        || stroke.is_some()
        || paints_focus_ring
        || n.surface_role.provides_fill()
    {
        let mut uniforms = UniformBlock::new();
        if let Some(c) = fill {
            // `dim_fill` lerps the painted color toward `fill` as the
            // inherited focus envelope rises. `inherited_focus_envelope`
            // here is the nearest focusable ancestor's envelope (the
            // band's parent text_input / text_area), so the band reads
            // as muted while the input is unfocused and saturates as
            // the focus animation completes.
            //
            // Resolve `dim` through the palette before mixing — `c` is
            // already palette-resolved by `apply_state` above, but
            // `dim_fill` comes straight from the El. Without this, the
            // unfocused band reads against the compile-time dark rgb
            // of the dim token and doesn't track a runtime palette swap.
            let resolved = match &n.dim_fill {
                Some(dim) => theme.resolve(**dim).mix(c, inherited_focus_envelope),
                None => c,
            };
            uniforms.insert("fill", UniformValue::Color(opaque(resolved, opacity)));
        }
        if let Some(c) = stroke {
            uniforms.insert("stroke", UniformValue::Color(opaque(c, opacity)));
            uniforms.insert("stroke_width", UniformValue::F32(painted_stroke_width));
        } else if n.explicit_stroke_width {
            // An authored width with no authored colour sizes the
            // border the role provides; written here, the role's
            // `default_f32` leaves it alone.
            uniforms.insert("stroke_width", UniformValue::F32(painted_stroke_width));
        }
        // `radius` carries the max corner so custom shaders that read
        // a scalar uniform see the same shape as before. Per-corner
        // values go on `radii` (tl, tr, br, bl) — stock::rounded_rect
        // and stock::image read this for the SDF; SVG bundle output
        // emits a `<path>` when corners differ, `<rect rx>` otherwise.
        uniforms.insert("radius", UniformValue::F32(painted_radius.max()));
        uniforms.insert("radii", UniformValue::Vec4(painted_radius.to_array()));
        // An authored `.shadow(0.0)` is written too: it is the
        // author's "flat", and an absent uniform would let the role
        // fill its own tier back in.
        if painted_shadow > 0.0 || n.explicit_shadow {
            uniforms.insert("shadow", UniformValue::F32(painted_shadow));
        }
        uniforms.insert("inner_rect", inner_rect_uniform(inner_painted_rect));
        // Focus ring rides on the node's own quad: the library injects a
        // `focus_color` (with the eased focus alpha already multiplied
        // into its rgba) plus `focus_width`. Positive width means outside
        // the layout rect; negative means an inside ring for dense flush rows.
        // Custom shaders read the same uniforms and decide for
        // themselves what to paint — the symmetry rule. `focus_within`
        // nodes ring here identically, driven by their own claimed
        // envelope; focusable nodes under a flagged ancestor are
        // suppressed via `paints_focus_ring`.
        if paints_focus_ring {
            let base = tokens::RING;
            let eased_alpha = (base.a * focus_ring_alpha * opacity).clamp(0.0, 1.0);
            uniforms.insert(
                "focus_color",
                UniformValue::Color(base.with_alpha(eased_alpha)),
            );
            let focus_width = match n.focus_ring_placement {
                FocusRingPlacement::Outside => tokens::RING_WIDTH,
                FocusRingPlacement::Inside => -tokens::RING_WIDTH,
            };
            uniforms.insert("focus_width", UniformValue::F32(focus_width));
        }
        // A decorative role frames a surface the node painted. Where
        // the node painted none — a ghost button, whose quad exists
        // only to carry the focus ring or the hover wash — there is
        // nothing to frame, and the role's border and shadow would
        // appear from nowhere on focus.
        let role = if n.fill.is_some() || n.stroke.is_some() || n.surface_role.provides_fill() {
            n.surface_role
        } else {
            SurfaceRole::None
        };
        theme.apply_surface_uniforms(role, opacity, &mut uniforms);
        insert_opacity(&mut uniforms, opacity);
        // Read shadow + stroke *after* theme has had its say — surface
        // roles (Panel/Popover/Sunken/...) can override either uniform,
        // and we want the painted rect to track what actually renders.
        let effective_shadow = match uniforms.get("shadow") {
            Some(UniformValue::F32(s)) => *s,
            _ => 0.0,
        };
        let effective_stroke_width = if uniforms.contains_key("stroke") {
            match uniforms.get("stroke_width") {
                Some(UniformValue::F32(w)) => *w,
                _ => 0.0,
            }
        } else {
            0.0
        };
        let focus_width =
            if paints_focus_ring && matches!(n.focus_ring_placement, FocusRingPlacement::Outside) {
                tokens::RING_WIDTH
            } else {
                0.0
            };
        let painted_rect = inner_painted_rect.outset(combined_overflow(
            painted_paint_overflow,
            effective_shadow,
            effective_stroke_width,
            focus_width,
        ));
        // Own chrome — fill, stroke, shadow band, focus ring — is
        // bounded by the ancestors' clips only. Scissoring it to the
        // layout rect cut the whole shadow and the outer half of the
        // stroke from every `.clip()` surface (menus, dialogs, sheets).
        out.push(DrawOp::Quad {
            id: n.computed_id.clone(),
            rect: painted_rect,
            scissor: inherited_scissor,
            shader: theme.surface_handle(role),
            uniforms,
        });
    }

    // Per-side borders — plain fill quads emitted immediately after
    // the surface quad, before text and children (in-flow children
    // painted later cover a border they overlap, matching CSS
    // z-order). Theme surface-role recipes rewrite *stroke* uniforms
    // only; border quads deliberately bypass them.
    if let Some(border) = n.border.as_deref() {
        push_border_edge_quads(
            n,
            border,
            inner_painted_rect,
            painted_radius,
            paint_scale,
            own_scissor,
            opacity,
            theme,
            out,
        );
    }

    if let Some(text) = &n.text {
        // `padding` on a text-bearing node insets the glyph rect the
        // same way it insets the children of a container node — so
        // `text("X").padding(...)` and `column([text("X")]).padding(...)`
        // produce visually identical results. Without this, padding on
        // a text node would silently inflate intrinsic measurement only
        // and disappear once `Align::Stretch` flattened the Hug width.
        let glyph_rect = inner_painted_rect.inset(painted_inset);
        if !rect_visible_in_scissor(glyph_rect, own_scissor)
            || painted_font_size < MIN_PAINTED_TEXT_PX
        {
            // Sub-pixel gate: under a deep viewport zoom-out the glyph
            // em box is a fraction of a logical pixel — MSDF renders it
            // as an illegible gray smear. Skipping saves the shape-cache
            // lookup, the glyph-run op, and the per-glyph paint work
            // downstream.
            stats.culled_text_ops += 1;
        } else {
            let display = text.clone();
            let display = match (n.text_wrap, n.text_max_lines) {
                (TextWrap::Wrap, Some(max_lines)) => text_metrics::clamp_text_to_lines_with_family(
                    &display,
                    painted_font_size,
                    n.font_family,
                    weight,
                    n.font_mono,
                    glyph_rect.w,
                    max_lines.get() as usize,
                ),
                _ => display,
            };
            let display = match (n.text_wrap, n.text_overflow) {
                (TextWrap::NoWrap, TextOverflow::Ellipsis) => {
                    // Budget is the border box, not the padded content box:
                    // glyphs may legitimately spill into the padding band
                    // (numeric_input's fixed-width spinner glyphs do), and
                    // pre-ellipsis they rendered fully there. Ellipsize only
                    // what would overflow the node's own box.
                    text_metrics::ellipsize_text_with_family(
                        &display,
                        painted_font_size,
                        n.font_family,
                        weight,
                        n.font_mono,
                        n.text_tabular_numerals,
                        inner_painted_rect.w,
                    )
                }
                _ => display,
            };
            let anchor = match n.text_align {
                TextAlign::Start => TextAnchor::Start,
                TextAlign::Center => TextAnchor::Middle,
                TextAlign::End => TextAnchor::End,
            };
            // A link is painted in the link colour, and the op says
            // so: resolved against the palette with every other
            // colour and faded with the node. The recorders used to
            // substitute the raw token afterwards, which skipped both.
            let text_color = match n.text_link {
                Some(_) => tokens::LINK_FOREGROUND,
                None => text_color.unwrap_or(tokens::FOREGROUND),
            };
            let text_color = opaque(text_color, opacity);
            let layout = text_metrics::layout_text_with_line_height_and_family(
                &display,
                painted_font_size,
                n.line_height * paint_scale,
                n.font_family,
                weight,
                n.font_mono,
                n.text_tabular_numerals,
                n.text_letter_spacing * paint_scale,
                n.text_wrap,
                match n.text_wrap {
                    TextWrap::NoWrap => None,
                    TextWrap::Wrap => Some(glyph_rect.w),
                },
            );

            push_selection_bands_for_text(
                n,
                ui_state,
                out,
                glyph_rect,
                own_scissor,
                opacity,
                &display,
                painted_font_size,
                effective_text_family(n),
                weight,
                n.text_wrap,
            );

            out.push(DrawOp::GlyphRun {
                id: n.computed_id.clone(),
                rect: glyph_rect,
                scissor: own_scissor,
                shader: ShaderHandle::Stock(StockShader::Text),
                color: text_color,
                text: display,
                size: painted_font_size,
                line_height: n.line_height * paint_scale,
                family: n.font_family,
                mono_family: n.mono_font_family,
                weight,
                mono: n.font_mono,
                wrap: n.text_wrap,
                anchor,
                layout,
                underline: n.text_underline || n.text_link.is_some(),
                strikethrough: n.text_strikethrough,
                link: n.text_link.clone(),
                tabular_numerals: n.text_tabular_numerals,
                letter_spacing: n.text_letter_spacing * paint_scale,
            });
        }
    }

    if let Some(source) = &n.icon {
        let color = opaque(text_color.unwrap_or(tokens::FOREGROUND), opacity);
        let inner = inner_painted_rect.inset(painted_inset);
        let icon_size = painted_font_size.min(inner.w).min(inner.h).max(1.0);
        let icon_rect = Rect::new(
            inner.center_x() - icon_size * 0.5,
            inner.center_y() - icon_size * 0.5,
            icon_size,
            icon_size,
        );
        out.push(DrawOp::Icon {
            id: n.computed_id.clone(),
            rect: icon_rect,
            scissor: own_scissor,
            source: source.clone(),
            color,
            opacity: opacity.clamp(0.0, 1.0),
            size: icon_size,
            stroke_width: n.icon_stroke_width * paint_scale,
        });
    }

    if let Some(image) = &n.image {
        let inner = inner_painted_rect.inset(painted_inset);
        let dest = n.image_fit.project(image.width(), image.height(), inner);
        // Always clip image draws to the El's content rect so `Cover`
        // / `None` overflow is cropped without forcing every author to
        // call `.clip()`. The clamp respects any inherited scissor —
        // when the El's `inner` is fully outside an ancestor clip,
        // `intersect_scissor` produces `Some(Rect::zero)` and the
        // renderer drops the draw (a bare `s.intersect(inner)` would
        // hand back `None`, which downstream means "no scissor" and
        // would paint the image full-bleed past the ancestor clip).
        let scissor = intersect_scissor(own_scissor, inner);
        // The tint multiplies the sampled colour, alpha included, so
        // an untinted image fades through a white one.
        let tint = match n.image_tint.as_ref() {
            Some(c) => Some(opaque(**c, opacity)),
            None if opacity < 1.0 => Some(Color::srgb_linear(1.0, 1.0, 1.0, opacity.max(0.0))),
            None => None,
        };
        out.push(DrawOp::Image {
            id: n.computed_id.clone(),
            rect: dest,
            scissor,
            image: image.clone(),
            tint,
            radius: painted_radius,
            fit: n.image_fit,
            range_limit: n.image_range_limit,
        });
    }

    if let Some(surface) = n.surface.as_deref()
        && let Some(crate::surface::SurfaceSource::Texture(tex)) = &surface.source
    {
        let inner = inner_painted_rect.inset(painted_inset);
        let (tw, th) = tex.size_px();
        let dest = surface.fit.project(tw, th, inner);
        // Always clip surface draws to the El's content rect so
        // `Cover` / `None` overflow and any out-of-bounds
        // `surface_transform` is cropped without forcing every author
        // to call `.clip()`. The clamp respects any inherited scissor;
        // see the matching block on the image branch above for why
        // this goes through `intersect_scissor` rather than a bare
        // `s.intersect(inner)`.
        let scissor = intersect_scissor(own_scissor, inner);
        out.push(DrawOp::AppTexture {
            id: n.computed_id.clone(),
            rect: dest,
            scissor,
            texture: tex.clone(),
            alpha: surface.alpha,
            fit: surface.fit,
            transform: surface.transform,
            opacity: opacity.clamp(0.0, 1.0),
        });
    }

    if let Some(spec) = &n.scene_source {
        let inner = inner_painted_rect.inset(painted_inset);
        let scissor = intersect_scissor(own_scissor, inner);
        // Resolve the camera. The pose comes from the framing policy:
        // Manual uses the app's pose verbatim; Auto/Fit frame the content
        // (keeping any app-supplied orbit angles). near/far are then sized
        // from the *full* view extent — content unioned with the grid/axes
        // reference bounds — so a grid larger than the data isn't clipped.
        // (Interactive orbit + animated re-centre read keyed `ui_state`
        // once that lands; until then this is a static framed view.)
        use crate::scene::Framing;
        let content =
            crate::scene::Scene3DData::content_bounds(&spec.meshes, &spec.points, &spec.lines);
        let base = spec.camera.unwrap_or_default();
        let pose = match spec.framing {
            // App owns the absolute pose.
            Framing::Manual => base,
            // Library-owned keyed camera (spring-animated; ticked just
            // before this pass). Falls back to a static fit only if the
            // node hasn't been ticked yet (shouldn't happen in the normal
            // prepare order, but keeps draw_ops total).
            Framing::Auto | Framing::Fit => ui_state
                .scene_camera(&n.computed_id)
                .unwrap_or_else(|| base.fitted(content)),
        };
        let mut view_bounds = content;
        if let Some(refs) = spec.style.reference_extent() {
            view_bounds = view_bounds.union(refs);
        }
        let camera = pose.resolve(view_bounds);
        let scene = std::sync::Arc::new(crate::scene::Scene3DData {
            meshes: spec.meshes.clone(),
            points: spec.points.clone(),
            lines: spec.lines.clone(),
            camera,
            lights: spec.lights,
            style: spec.style,
            // Capture depth when the scene carries labels to occlude — axis
            // labels or per-point labels/tooltips.
            capture_depth: spec.axes.is_some() || spec.points.iter().any(|p| p.labels.is_some()),
        });
        out.push(DrawOp::Scene3D {
            id: n.computed_id.clone(),
            rect: inner,
            scissor,
            scene,
            opacity: opacity.clamp(0.0, 1.0),
        });
        // Axis labels are backend-neutral text, projected through the same
        // resolved camera and emitted after the scene op so they paint on
        // top of the composited 3D content.
        if let Some(axes) = &spec.axes {
            push_axis_labels(
                axes,
                &spec.style.grid,
                &camera,
                inner,
                scissor,
                &n.computed_id,
                opacity,
                ui_state.scene_depth(&n.computed_id),
                out,
            );
        }
        // Per-point labels / hover tooltips, projected through the same
        // camera + depth map.
        for (mi, draw) in spec.points.iter().enumerate() {
            if draw.labels.is_some() {
                let pick = push_point_labels(
                    draw,
                    &camera,
                    inner,
                    scissor,
                    &n.computed_id,
                    mi,
                    opacity,
                    ui_state.scene_depth(&n.computed_id),
                    ui_state.pointer_pos,
                    out,
                );
                if let Some((d2, point)) = pick {
                    stats.consider_pick(
                        d2,
                        crate::scene::ScenePointPick {
                            scene: n.computed_id.to_string(),
                            mark: mi,
                            point,
                        },
                    );
                }
            }
        }
    }

    if let Some(spec) = &n.plot_source {
        let inner = inner_painted_rect.inset(painted_inset);
        push_plot(
            spec,
            &n.computed_id,
            inner,
            own_scissor,
            ui_state,
            opacity,
            out,
        );
    }

    if let Some(asset) = &n.vector_source {
        let inner = inner_painted_rect.inset(painted_inset);
        // See the image branch above for the empty-intersection
        // rationale behind `intersect_scissor`.
        let scissor = intersect_scissor(own_scissor, inner);
        // A mask's one colour carries the node's opacity. A painted
        // asset's colours live in the asset, so the opacity rides on
        // the op for the backend to apply.
        use crate::vector::VectorRenderMode;
        let render_mode = match n.vector_render_mode.as_deref().copied() {
            Some(VectorRenderMode::Mask { color }) => VectorRenderMode::Mask {
                color: opaque(color, opacity),
            },
            Some(VectorRenderMode::Painted) | None => VectorRenderMode::Painted,
        };
        out.push(DrawOp::Vector {
            id: n.computed_id.clone(),
            rect: inner,
            scissor,
            asset: asset.clone(),
            render_mode,
            opacity: opacity.clamp(0.0, 1.0),
        });
    }

    if matches!(n.kind, Kind::Math) {
        if let Some(source) = &n.selection_source {
            push_atomic_selection_band(
                n,
                ui_state,
                out,
                inner_painted_rect.inset(painted_inset),
                own_scissor,
                opacity,
                source.visible_len(),
            );
        }
        if let Some(expr) = &n.math {
            push_math_ops(
                n,
                expr,
                inner_painted_rect.inset(painted_inset),
                painted_font_size,
                own_scissor,
                opacity,
                out,
            );
        }
        return;
    }

    // Attributed paragraph: aggregate child Text/HardBreak runs into one
    // DrawOp::AttributedText so cosmic-text shapes the runs together
    // (wrapping crosses run boundaries like real prose). Skip recursion
    // into children — they're encoded in the runs and don't paint
    // independently.
    if matches!(n.kind, Kind::Inlines) {
        let glyph_rect = inner_painted_rect.inset(painted_inset);
        if !rect_visible_in_scissor(glyph_rect, own_scissor) {
            stats.culled_text_ops += 1;
            return;
        }
        let inline_size = inline_paragraph_font_size(n) * paint_scale;
        let inline_line_height = inline_paragraph_line_height(n) * paint_scale;
        if n.children.iter().any(|c| matches!(c.kind, Kind::Math)) {
            push_inline_mixed_ops(
                n,
                ui_state,
                glyph_rect,
                own_scissor,
                opacity,
                paint_scale,
                out,
            );
            return;
        }
        if let Some(source) = &n.selection_source {
            if matches!(n.text_wrap, TextWrap::NoWrap) {
                push_selection_bands_for_inlines(
                    n,
                    ui_state,
                    out,
                    glyph_rect,
                    own_scissor,
                    opacity,
                    &source.visible,
                    inline_size,
                    inline_line_height,
                );
            } else {
                push_selection_bands_for_text(
                    n,
                    ui_state,
                    out,
                    glyph_rect,
                    own_scissor,
                    opacity,
                    &source.visible,
                    inline_size,
                    effective_text_family(n),
                    FontWeight::Regular,
                    n.text_wrap,
                );
            }
        }
        let runs = collect_inline_runs(n, opacity);
        let anchor = match n.text_align {
            TextAlign::Start => TextAnchor::Start,
            TextAlign::Center => TextAnchor::Middle,
            TextAlign::End => TextAnchor::End,
        };
        let layout = text_metrics::layout_runs(
            &runs,
            inline_size,
            inline_line_height,
            n.font_family,
            n.text_wrap,
            match n.text_wrap {
                TextWrap::NoWrap => None,
                TextWrap::Wrap => Some(glyph_rect.w),
            },
        );
        out.push(DrawOp::AttributedText {
            id: n.computed_id.clone(),
            rect: glyph_rect,
            scissor: own_scissor,
            shader: ShaderHandle::Stock(StockShader::Text),
            runs,
            size: inline_size,
            line_height: inline_line_height,
            wrap: n.text_wrap,
            anchor,
            layout,
        });
        return;
    }

    for c in &n.children {
        push_node(
            c,
            ui_state,
            theme,
            out,
            own_scissor,
            xf,
            opacity,
            child_disabled_fade,
            child_focus_envelope,
            child_hover_envelope,
            child_press_envelope,
            child_interaction_envelope,
            // A `focus_within` node owns the ring for its whole subtree
            // — structurally, not only while focus is inside — so a
            // blurred descendant's fading ring is suppressed too (the
            // group's own envelope carries the fade-out instead).
            ring_claimed || n.focus_within,
            child_content_scale,
            stats,
        );
    }

    // Scrollbar thumb. Painted *after* children so it sits on top
    // visually, with `own_scissor` so it inherits the scrollable's
    // clip but is otherwise free of the scroll offset (the layout
    // pass shifts the children, not the thumb). `scroll.thumb_rects` is
    // populated only when the scrollable opted in and content
    // overflows, so the gating is implicit. When the pointer is
    // anywhere within the track or a drag is active, the visible
    // thumb thickens to `SCROLLBAR_THUMB_WIDTH_ACTIVE`, anchored to the
    // edge it sits against (right, or bottom along a row-axis
    // scrollable), so the cursor sits inside the thumb instead of
    // pinning the track's outer edge.
    if let Some(thumb_rect) = ui_state.scroll.thumb_rects.get(&*n.computed_id) {
        let active = thumb_is_active(n, ui_state);
        let visible = if !active {
            *thumb_rect
        } else if n.scrolls_horizontally() {
            let new_h = tokens::SCROLLBAR_THUMB_WIDTH_ACTIVE.max(thumb_rect.h);
            Rect::new(
                thumb_rect.x,
                thumb_rect.bottom() - new_h,
                thumb_rect.w,
                new_h,
            )
        } else {
            let new_w = tokens::SCROLLBAR_THUMB_WIDTH_ACTIVE.max(thumb_rect.w);
            Rect::new(
                thumb_rect.right() - new_w,
                thumb_rect.y,
                new_w,
                thumb_rect.h,
            )
        };
        let painted_thumb = xf.map_rect(visible);
        let base_fill = if active {
            tokens::SCROLLBAR_THUMB_FILL_ACTIVE
        } else {
            tokens::SCROLLBAR_THUMB_FILL
        };
        let mut uniforms = UniformBlock::new();
        uniforms.insert("fill", UniformValue::Color(opaque(base_fill, opacity)));
        uniforms.insert("radius", UniformValue::F32(visible.w.min(visible.h) * 0.5));
        uniforms.insert("inner_rect", inner_rect_uniform(painted_thumb));
        out.push(DrawOp::Quad {
            id: format!("{}.scrollbar-thumb", n.computed_id).into(),
            rect: painted_thumb,
            scissor: own_scissor,
            shader: ShaderHandle::Stock(StockShader::RoundedRect),
            uniforms,
        });
    }
}

/// Emit the per-side border quads of `n`. At radius 0 that is one
/// plain fill quad per bordered side, ids `{id}.border-t` / `-b` /
/// `-l` / `-r` (the multi-quad shape the scrollbar thumb and math
/// rules use), each sitting just inside the rect. With rounded corners
/// the border has to follow the arc, so [`push_border_ring_quads`]
/// takes over. The color falls back to `tokens::BORDER`, resolved
/// through the theme palette so palette swaps track.
#[allow(clippy::too_many_arguments)]
fn push_border_edge_quads(
    n: &El,
    border: &BorderSpec,
    rect: Rect,
    radius: Corners,
    paint_scale: f32,
    scissor: Option<Rect>,
    opacity: f32,
    theme: &Theme,
    out: &mut Vec<DrawOp>,
) {
    let color = opaque(
        theme.resolve(border.color.unwrap_or(tokens::BORDER)),
        opacity,
    );
    if color.a <= 0.0 {
        // Fully transparent (e.g. `border-color: transparent` via the
        // importer, or a faded-out subtree) — the sides still consume
        // layout, but there is nothing to paint.
        return;
    }
    let w = border.widths.scaled(paint_scale);
    // Clamp each corner to half the shorter side — the same clamp the
    // rounded-rect painter applies — so an over-large radius (a pill's
    // 999) degrades to a centered partial edge instead of a negative
    // span that drops the edge entirely.
    let cap = rect.w.min(rect.h) * 0.5;
    let radius = Corners {
        tl: radius.tl.min(cap),
        tr: radius.tr.min(cap),
        br: radius.br.min(cap),
        bl: radius.bl.min(cap),
    };
    if radius.max() > 0.0 {
        push_border_ring_quads(n, w, color, rect, radius, scissor, out);
        return;
    }
    let edges = [
        (
            "border-t",
            Rect::new(
                rect.x + radius.tl,
                rect.y,
                rect.w - radius.tl - radius.tr,
                w.top,
            ),
        ),
        (
            "border-b",
            Rect::new(
                rect.x + radius.bl,
                rect.bottom() - w.bottom,
                rect.w - radius.bl - radius.br,
                w.bottom,
            ),
        ),
        (
            "border-l",
            Rect::new(
                rect.x,
                rect.y + radius.tl,
                w.left,
                rect.h - radius.tl - radius.bl,
            ),
        ),
        (
            "border-r",
            Rect::new(
                rect.right() - w.right,
                rect.y + radius.tr,
                w.right,
                rect.h - radius.tr - radius.br,
            ),
        ),
    ];
    for (suffix, edge) in edges {
        if edge.w <= 0.0 || edge.h <= 0.0 {
            continue;
        }
        let mut uniforms = UniformBlock::new();
        uniforms.insert("fill", UniformValue::Color(color));
        uniforms.insert("radius", UniformValue::F32(0.0));
        uniforms.insert("inner_rect", inner_rect_uniform(edge));
        out.push(DrawOp::Quad {
            id: format!("{}.{suffix}", n.computed_id).into(),
            rect: edge,
            scissor,
            shader: ShaderHandle::Stock(StockShader::RoundedRect),
            uniforms,
        });
    }
}

/// Rounded-corner per-side borders. CSS draws the border along the
/// corner arc with an outer radius `r` and an inner radius `r − w`;
/// that is exactly a stroke of width `w` centred on the box inset by
/// `w / 2` with radii `r − w / 2`, which `stock::rounded_rect` already
/// paints. Four equal widths collapse to one such ring (`{id}.border`).
/// Otherwise each bordered side gets its own ring, scissored to the
/// side's band — the straight run plus the two quarter arcs it owns,
/// which is where CSS mitres the join when the neighbouring side has
/// no border. Adjacent bordered sides of different widths double-paint
/// their shared arc; in an opaque colour that is invisible.
#[allow(clippy::too_many_arguments)]
fn push_border_ring_quads(
    n: &El,
    w: Sides,
    color: Color,
    rect: Rect,
    radius: Corners,
    scissor: Option<Rect>,
    out: &mut Vec<DrawOp>,
) {
    let push = |suffix: &str, width: f32, band: Option<Rect>, out: &mut Vec<DrawOp>| {
        if width <= 0.0 {
            return;
        }
        let half = width * 0.5;
        let inner = rect.inset(Sides::all(half));
        let radii = Corners {
            tl: (radius.tl - half).max(0.0),
            tr: (radius.tr - half).max(0.0),
            br: (radius.br - half).max(0.0),
            bl: (radius.bl - half).max(0.0),
        };
        let scissor = match band {
            Some(band) => {
                let s = intersect_scissor(scissor, band);
                if !rect_visible_in_scissor(rect, s) {
                    return;
                }
                s
            }
            None => scissor,
        };
        let mut uniforms = UniformBlock::new();
        uniforms.insert("stroke", UniformValue::Color(color));
        uniforms.insert("stroke_width", UniformValue::F32(width));
        uniforms.insert("radius", UniformValue::F32(radii.max()));
        uniforms.insert("radii", UniformValue::Vec4(radii.to_array()));
        uniforms.insert("inner_rect", inner_rect_uniform(inner));
        out.push(DrawOp::Quad {
            id: format!("{}.{suffix}", n.computed_id).into(),
            rect,
            scissor,
            shader: ShaderHandle::Stock(StockShader::RoundedRect),
            uniforms,
        });
    };

    let uniform = w.top > 0.0 && w.top == w.bottom && w.top == w.left && w.top == w.right;
    if uniform {
        push("border", w.top, None, out);
        return;
    }
    // A side's band reaches past its arcs by a pixel so the ring's
    // anti-aliasing tail on the inner edge is never clipped; the extra
    // row is straight border either way.
    let band_t = radius.tl.max(radius.tr).max(w.top) + 1.0;
    let band_b = radius.bl.max(radius.br).max(w.bottom) + 1.0;
    let band_l = radius.tl.max(radius.bl).max(w.left) + 1.0;
    let band_r = radius.tr.max(radius.br).max(w.right) + 1.0;
    push(
        "border-t",
        w.top,
        Some(Rect::new(rect.x, rect.y, rect.w, band_t.min(rect.h))),
        out,
    );
    push(
        "border-b",
        w.bottom,
        Some(Rect::new(
            rect.x,
            rect.bottom() - band_b.min(rect.h),
            rect.w,
            band_b.min(rect.h),
        )),
        out,
    );
    push(
        "border-l",
        w.left,
        Some(Rect::new(rect.x, rect.y, band_l.min(rect.w), rect.h)),
        out,
    );
    push(
        "border-r",
        w.right,
        Some(Rect::new(
            rect.right() - band_r.min(rect.w),
            rect.y,
            band_r.min(rect.w),
            rect.h,
        )),
        out,
    );
}

fn push_math_ops(
    n: &El,
    expr: &crate::math::MathExpr,
    rect: Rect,
    font_size: f32,
    scissor: Option<Rect>,
    opacity: f32,
    out: &mut Vec<DrawOp>,
) {
    // `font_size` is resolved by the caller so the layout here agrees
    // with whatever pass produced `rect` — `n.font_size * n.scale` for
    // a standalone math node, `child.font_size * parent.scale` for a
    // run inside a mixed-inline paragraph (matching the scale
    // convention of the sibling text chunks).
    let layout = crate::math::layout_math(expr, font_size, n.math_display);
    let origin_x = match n.math_display {
        crate::math::MathDisplay::Inline => rect.x,
        crate::math::MathDisplay::Block => rect.x + ((rect.w - layout.width) * 0.5).max(0.0),
    };
    let baseline_y = rect.y + layout.ascent;
    let color = opaque(crate::math::resolved_math_color(n.text_color), opacity);
    for (i, atom) in layout.atoms.iter().enumerate() {
        match atom {
            crate::math::MathAtom::Glyph {
                text,
                x,
                y_baseline,
                size,
                weight,
                ..
            } => {
                let glyph_layout = crate::math::math_glyph_layout(text, *size, *weight);
                let glyph_baseline = glyph_layout
                    .lines
                    .first()
                    .map(|line| line.baseline)
                    .unwrap_or_else(|| crate::text::metrics::line_height(*size) * 0.75);
                let glyph_rect = Rect::new(
                    origin_x + x,
                    baseline_y + y_baseline - glyph_baseline,
                    glyph_layout.width,
                    glyph_layout.height,
                );
                out.push(DrawOp::GlyphRun {
                    id: format!("{}.math-glyph.{i}", n.computed_id).into(),
                    rect: glyph_rect,
                    scissor,
                    shader: ShaderHandle::Stock(StockShader::Text),
                    color,
                    text: text.clone(),
                    size: *size,
                    line_height: crate::text::metrics::line_height(*size),
                    family: n.font_family,
                    mono_family: n.mono_font_family,
                    weight: *weight,
                    mono: false,
                    wrap: TextWrap::NoWrap,
                    anchor: TextAnchor::Start,
                    layout: glyph_layout,
                    underline: false,
                    strikethrough: false,
                    link: None,
                    tabular_numerals: false,
                    letter_spacing: 0.0,
                });
            }
            crate::math::MathAtom::GlyphId {
                glyph_id,
                rect,
                view_box,
            } => {
                push_math_glyph_id_op(
                    n, *glyph_id, *rect, *view_box, origin_x, baseline_y, scissor, color, i, out,
                );
            }
            crate::math::MathAtom::Rule { rect: atom_rect } => {
                let rule_rect = Rect::new(
                    origin_x + atom_rect.x,
                    baseline_y + atom_rect.y,
                    atom_rect.w,
                    atom_rect.h,
                );
                let mut uniforms = UniformBlock::new();
                uniforms.insert("fill", UniformValue::Color(color));
                uniforms.insert("radius", UniformValue::F32(0.0));
                uniforms.insert("inner_rect", inner_rect_uniform(rule_rect));
                out.push(DrawOp::Quad {
                    id: format!("{}.math-rule.{i}", n.computed_id).into(),
                    rect: rule_rect,
                    scissor,
                    shader: ShaderHandle::Stock(StockShader::RoundedRect),
                    uniforms,
                });
            }
            crate::math::MathAtom::Radical { points, thickness } => {
                push_math_radical_op(
                    n, points, *thickness, origin_x, baseline_y, scissor, color, i, out,
                );
            }
            crate::math::MathAtom::Delimiter {
                delimiter,
                rect,
                thickness,
            } => {
                push_math_delimiter_op(
                    n, delimiter, *rect, *thickness, origin_x, baseline_y, scissor, color, i, out,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn push_math_glyph_id_op(
    n: &El,
    glyph_id: u16,
    atom_rect: Rect,
    view_box: Rect,
    origin_x: f32,
    baseline_y: f32,
    scissor: Option<Rect>,
    color: Color,
    atom_index: usize,
    out: &mut Vec<DrawOp>,
) {
    use crate::vector::VectorRenderMode;

    let Some(asset) = math_glyph_vector_asset(glyph_id, view_box) else {
        return;
    };
    out.push(DrawOp::Vector {
        id: format!("{}.math-glyph-id.{atom_index}", n.computed_id).into(),
        rect: Rect::new(
            origin_x + atom_rect.x,
            baseline_y + atom_rect.y,
            atom_rect.w,
            atom_rect.h,
        ),
        scissor,
        asset: std::sync::Arc::new(asset),
        render_mode: VectorRenderMode::Mask { color },
        opacity: 1.0,
    });
}

// Exact math glyphs are outlined straight from NotoSansMath, which ships
// behind the `symbols` font feature. Without it there is no face to outline,
// so the caller falls back to skipping the op (mirrors
// `open_type_math_constants` in `math.rs`).
#[cfg(not(feature = "symbols"))]
fn math_glyph_vector_asset(_glyph_id: u16, _view_box: Rect) -> Option<crate::vector::VectorAsset> {
    None
}

#[cfg(feature = "symbols")]
fn math_glyph_vector_asset(glyph_id: u16, view_box: Rect) -> Option<crate::vector::VectorAsset> {
    use crate::vector::{
        VectorAsset, VectorColor, VectorFill, VectorFillRule, VectorPath, VectorSegment,
    };

    const MAX_SOURCE_DIM: f32 = 24.0;

    struct Outline {
        segments: Vec<VectorSegment>,
    }

    impl ttf_parser::OutlineBuilder for Outline {
        fn move_to(&mut self, x: f32, y: f32) {
            self.segments.push(VectorSegment::MoveTo([x, -y]));
        }

        fn line_to(&mut self, x: f32, y: f32) {
            self.segments.push(VectorSegment::LineTo([x, -y]));
        }

        fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
            self.segments
                .push(VectorSegment::QuadTo([x1, -y1], [x, -y]));
        }

        fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
            self.segments
                .push(VectorSegment::CubicTo([x1, -y1], [x2, -y2], [x, -y]));
        }

        fn close(&mut self) {
            self.segments.push(VectorSegment::Close);
        }
    }

    let Ok(face) = ttf_parser::Face::parse(damascene_fonts::NOTO_SANS_MATH_REGULAR, 0) else {
        return None;
    };
    let mut outline = Outline {
        segments: Vec::new(),
    };
    let _ = face.outline_glyph(ttf_parser::GlyphId(glyph_id), &mut outline)?;
    if outline.segments.is_empty() {
        return None;
    }
    if view_box.w <= 0.0 || view_box.h <= 0.0 {
        return None;
    }
    let scale = MAX_SOURCE_DIM / view_box.w.max(view_box.h);
    normalize_vector_segments(&mut outline.segments, view_box, scale);
    let normalized_view_box = [0.0, 0.0, view_box.w * scale, view_box.h * scale];
    let path = VectorPath {
        segments: outline.segments,
        fill: Some(VectorFill {
            color: VectorColor::CurrentColor,
            opacity: 1.0,
            rule: VectorFillRule::NonZero,
        }),
        stroke: None,
        clip: None,
    };
    Some(VectorAsset::from_paths(normalized_view_box, vec![path]))
}

#[cfg(feature = "symbols")]
fn normalize_vector_segments(
    segments: &mut [crate::vector::VectorSegment],
    view_box: Rect,
    scale: f32,
) {
    use crate::vector::VectorSegment;

    let normalize = |point: &mut [f32; 2]| {
        point[0] = (point[0] - view_box.x) * scale;
        point[1] = (point[1] - view_box.y) * scale;
    };
    for segment in segments {
        match segment {
            VectorSegment::MoveTo(point) | VectorSegment::LineTo(point) => normalize(point),
            VectorSegment::QuadTo(control, point) => {
                normalize(control);
                normalize(point);
            }
            VectorSegment::CubicTo(control_a, control_b, point) => {
                normalize(control_a);
                normalize(control_b);
                normalize(point);
            }
            VectorSegment::Close => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn push_math_radical_op(
    n: &El,
    points: &[[f32; 2]; 5],
    thickness: f32,
    origin_x: f32,
    baseline_y: f32,
    scissor: Option<Rect>,
    color: Color,
    atom_index: usize,
    out: &mut Vec<DrawOp>,
) {
    use crate::vector::{PathBuilder, VectorAsset, VectorLineJoin, VectorRenderMode};

    let min_x = points.iter().map(|p| p[0]).fold(f32::INFINITY, f32::min);
    let max_x = points
        .iter()
        .map(|p| p[0])
        .fold(f32::NEG_INFINITY, f32::max);
    let min_y = points.iter().map(|p| p[1]).fold(f32::INFINITY, f32::min);
    let max_y = points
        .iter()
        .map(|p| p[1])
        .fold(f32::NEG_INFINITY, f32::max);
    let pad = thickness * 0.5;
    let local = |p: [f32; 2]| [p[0] - min_x + pad, p[1] - min_y + pad];
    let [p0, p1, p2, p3, p4] = points.map(local);
    let rect = Rect::new(
        origin_x + min_x - pad,
        baseline_y + min_y - pad,
        max_x - min_x + pad * 2.0,
        max_y - min_y + pad * 2.0,
    );
    let path = PathBuilder::new()
        .move_to(p0[0], p0[1])
        .line_to(p1[0], p1[1])
        .line_to(p2[0], p2[1])
        .line_to(p3[0], p3[1])
        .line_to(p4[0], p4[1])
        .stroke_solid(color, thickness)
        .stroke_line_join(VectorLineJoin::Miter)
        .build();
    let asset = VectorAsset::from_paths([0.0, 0.0, rect.w, rect.h], vec![path]);
    out.push(DrawOp::Vector {
        id: format!("{}.math-radical.{atom_index}", n.computed_id).into(),
        rect,
        scissor,
        asset: std::sync::Arc::new(asset),
        render_mode: VectorRenderMode::Painted,
        // The one stroke colour above is final.
        opacity: 1.0,
    });
}

#[allow(clippy::too_many_arguments)]
fn push_math_delimiter_op(
    n: &El,
    delimiter: &str,
    atom_rect: Rect,
    thickness: f32,
    origin_x: f32,
    baseline_y: f32,
    scissor: Option<Rect>,
    color: Color,
    atom_index: usize,
    out: &mut Vec<DrawOp>,
) {
    use crate::vector::{
        PathBuilder, VectorAsset, VectorLineCap, VectorLineJoin, VectorRenderMode,
    };

    let pad = thickness * 0.5;
    let rect = Rect::new(
        origin_x + atom_rect.x - pad,
        baseline_y + atom_rect.y - pad,
        atom_rect.w + pad * 2.0,
        atom_rect.h + pad * 2.0,
    );
    let w = atom_rect.w;
    let h = atom_rect.h;
    let x = |v: f32| v + pad;
    let y = |v: f32| v + pad;
    let base = PathBuilder::new();
    let path = match delimiter {
        "(" => base.move_to(x(w * 0.86), y(0.0)).cubic_to(
            x(w * 0.10),
            y(h * 0.10),
            x(w * 0.10),
            y(h * 0.90),
            x(w * 0.86),
            y(h),
        ),
        ")" => base.move_to(x(w * 0.14), y(0.0)).cubic_to(
            x(w * 0.90),
            y(h * 0.10),
            x(w * 0.90),
            y(h * 0.90),
            x(w * 0.14),
            y(h),
        ),
        "[" => base
            .move_to(x(w * 0.88), y(0.0))
            .line_to(x(w * 0.12), y(0.0))
            .line_to(x(w * 0.12), y(h))
            .line_to(x(w * 0.88), y(h)),
        "]" => base
            .move_to(x(w * 0.12), y(0.0))
            .line_to(x(w * 0.88), y(0.0))
            .line_to(x(w * 0.88), y(h))
            .line_to(x(w * 0.12), y(h)),
        "{" => base
            .move_to(x(w * 0.86), y(0.0))
            .cubic_to(
                x(w * 0.20),
                y(h * 0.04),
                x(w * 0.56),
                y(h * 0.39),
                x(w * 0.18),
                y(h * 0.48),
            )
            .quad_to(x(w * 0.04), y(h * 0.50), x(w * 0.18), y(h * 0.52))
            .cubic_to(
                x(w * 0.56),
                y(h * 0.61),
                x(w * 0.20),
                y(h * 0.96),
                x(w * 0.86),
                y(h),
            ),
        "}" => base
            .move_to(x(w * 0.14), y(0.0))
            .cubic_to(
                x(w * 0.80),
                y(h * 0.04),
                x(w * 0.44),
                y(h * 0.39),
                x(w * 0.82),
                y(h * 0.48),
            )
            .quad_to(x(w * 0.96), y(h * 0.50), x(w * 0.82), y(h * 0.52))
            .cubic_to(
                x(w * 0.44),
                y(h * 0.61),
                x(w * 0.80),
                y(h * 0.96),
                x(w * 0.14),
                y(h),
            ),
        "|" => base.move_to(x(w * 0.5), y(0.0)).line_to(x(w * 0.5), y(h)),
        "‖" => base
            .move_to(x(w * 0.34), y(0.0))
            .line_to(x(w * 0.34), y(h))
            .move_to(x(w * 0.66), y(0.0))
            .line_to(x(w * 0.66), y(h)),
        "⟨" => base
            .move_to(x(w * 0.84), y(0.0))
            .line_to(x(w * 0.18), y(h * 0.5))
            .line_to(x(w * 0.84), y(h)),
        "⟩" => base
            .move_to(x(w * 0.16), y(0.0))
            .line_to(x(w * 0.82), y(h * 0.5))
            .line_to(x(w * 0.16), y(h)),
        "⌊" => base
            .move_to(x(w * 0.18), y(0.0))
            .line_to(x(w * 0.18), y(h))
            .line_to(x(w * 0.88), y(h)),
        "⌋" => base
            .move_to(x(w * 0.82), y(0.0))
            .line_to(x(w * 0.82), y(h))
            .line_to(x(w * 0.12), y(h)),
        "⌈" => base
            .move_to(x(w * 0.88), y(0.0))
            .line_to(x(w * 0.18), y(0.0))
            .line_to(x(w * 0.18), y(h)),
        "⌉" => base
            .move_to(x(w * 0.12), y(0.0))
            .line_to(x(w * 0.82), y(0.0))
            .line_to(x(w * 0.82), y(h)),
        _ => return,
    }
    .stroke_solid(color, thickness)
    .stroke_line_cap(VectorLineCap::Round)
    .stroke_line_join(VectorLineJoin::Round)
    .build();

    let asset = VectorAsset::from_paths([0.0, 0.0, rect.w, rect.h], vec![path]);
    out.push(DrawOp::Vector {
        id: format!("{}.math-delimiter.{atom_index}", n.computed_id).into(),
        rect,
        scissor,
        asset: std::sync::Arc::new(asset),
        render_mode: VectorRenderMode::Painted,
        // The one stroke colour above is final.
        opacity: 1.0,
    });
}

fn push_inline_mixed_ops(
    n: &El,
    ui_state: &UiState,
    rect: Rect,
    scissor: Option<Rect>,
    opacity: f32,
    // The caller's composed paint scale (`xf.s * content_scale`): the
    // node's own + ancestor paint scales plus any enclosing
    // `viewport()` zoom. One scale convention end to end keeps line
    // breaks, item x offsets, and painted glyph widths agreeing on
    // scaled paragraphs — the wrap pass runs in the same scaled space
    // as `rect` and as the glyph emission in `flush_inline_mixed_line`
    // (`child.font_size * paint.scale`).
    scale: f32,
    out: &mut Vec<DrawOp>,
) {
    let mut breaker = crate::text::inline_mixed::MixedInlineBreaker::new(
        n.text_wrap,
        Some(rect.w),
        n.font_size * scale * 0.82,
        n.font_size * scale * 0.22,
        n.line_height * scale,
    );
    let mut line_items = Vec::new();
    let selected = n.selection_source.as_ref().and_then(|source| {
        selection_range_for_node(n, ui_state, source.visible_len()).map(|(lo, hi)| lo..hi)
    });
    let paint = InlineMixedLinePaint {
        parent: n,
        scale,
        rect,
        scissor,
        opacity,
        selected: selected.as_ref(),
    };
    let mut visible_cursor = 0usize;

    let finish_line =
        |line_items: &mut Vec<InlineMixedItem>,
         out: &mut Vec<DrawOp>,
         breaker: &mut crate::text::inline_mixed::MixedInlineBreaker| {
            let line = breaker.finish_line();
            flush_inline_mixed_line(&paint, line.top, line.ascent, line_items, out);
        };

    for (i, child) in n.children.iter().enumerate() {
        match child.kind {
            Kind::HardBreak => {
                finish_line(&mut line_items, out, &mut breaker);
                visible_cursor += "\n".len();
                continue;
            }
            Kind::Text => {
                if let Some(text) = &child.text {
                    for (chunk_i, chunk) in inline_text_chunks(text).into_iter().enumerate() {
                        let chunk_visible = visible_cursor..(visible_cursor + chunk.len());
                        visible_cursor += chunk.len();
                        let is_space = chunk.chars().all(char::is_whitespace);
                        if breaker.skips_leading_space(is_space) {
                            continue;
                        }
                        let (w, ascent, descent) =
                            inline_text_chunk_paint_metrics(child, chunk, scale);
                        if breaker.wraps_before(is_space, w) {
                            finish_line(&mut line_items, out, &mut breaker);
                        }
                        if breaker.skips_overflowing_space(is_space, w) {
                            continue;
                        }
                        if is_space && !matches!(line_items.last(), Some(InlineMixedItem::Text(_)))
                        {
                            breaker.push(w, ascent, descent);
                            continue;
                        }
                        push_inline_text_item(
                            &mut line_items,
                            child,
                            i,
                            chunk_i,
                            chunk,
                            chunk_visible,
                            breaker.x(),
                        );
                        breaker.push(w, ascent, descent);
                    }
                }
                continue;
            }
            Kind::Math => {
                if let Some(expr) = &child.math {
                    let layout =
                        crate::math::layout_math(expr, child.font_size * scale, child.math_display);
                    if breaker.wraps_before(false, layout.width) {
                        finish_line(&mut line_items, out, &mut breaker);
                    }
                    let width = layout.width;
                    let ascent = layout.ascent;
                    let descent = layout.descent;
                    let visible_len = "\u{fffc}".len();
                    let visible = visible_cursor..(visible_cursor + visible_len);
                    visible_cursor += visible_len;
                    line_items.push(InlineMixedItem::Math {
                        child: child.clone(),
                        expr: expr.clone(),
                        x: breaker.x(),
                        layout,
                        visible,
                    });
                    breaker.push(width, ascent, descent);
                }
            }
            _ => {
                let (w, ascent, descent) = inline_child_paint_metrics(child, scale);
                if breaker.wraps_before(false, w) {
                    finish_line(&mut line_items, out, &mut breaker);
                }
                breaker.push(w, ascent, descent);
            }
        }
    }
    let line = breaker.finish_line();
    flush_inline_mixed_line(&paint, line.top, line.ascent, &mut line_items, out);
}

enum InlineMixedItem {
    Text(InlineTextItem),
    Math {
        child: El,
        expr: std::sync::Arc<crate::math::MathExpr>,
        x: f32,
        layout: crate::math::MathLayout,
        visible: std::ops::Range<usize>,
    },
}

struct InlineTextItem {
    child: El,
    text: String,
    x: f32,
    child_index: usize,
    chunk_index: usize,
    visible: std::ops::Range<usize>,
}

struct InlineMixedLinePaint<'a> {
    parent: &'a El,
    /// Effective glyph scale: the parent's own `scale` folded with any
    /// enclosing `viewport()` zoom (`content_scale`). Used in place of
    /// `parent.scale` so emitted glyphs/math track the canvas zoom.
    scale: f32,
    rect: Rect,
    scissor: Option<Rect>,
    opacity: f32,
    selected: Option<&'a std::ops::Range<usize>>,
}

fn push_inline_text_item(
    items: &mut Vec<InlineMixedItem>,
    child: &El,
    child_index: usize,
    chunk_index: usize,
    text: &str,
    visible: std::ops::Range<usize>,
    x: f32,
) {
    if text.is_empty() {
        return;
    }
    if let Some(InlineMixedItem::Text(prev)) = items.last_mut()
        && same_inline_text_style(&prev.child, child)
    {
        prev.text.push_str(text);
        prev.visible.end = visible.end;
        return;
    }
    items.push(InlineMixedItem::Text(InlineTextItem {
        child: child.clone(),
        text: text.to_string(),
        x,
        child_index,
        chunk_index,
        visible,
    }));
}

fn flush_inline_mixed_line(
    paint: &InlineMixedLinePaint<'_>,
    line_top: f32,
    line_ascent: f32,
    items: &mut Vec<InlineMixedItem>,
    out: &mut Vec<DrawOp>,
) {
    let baseline_y = paint.rect.y + line_top + line_ascent;
    for item in items.drain(..) {
        match item {
            InlineMixedItem::Text(item) => {
                push_inline_text_chunk(
                    paint.parent,
                    paint.scale,
                    &item.child,
                    &item.text,
                    item.child_index,
                    item.chunk_index,
                    selection_overlap(paint.selected, &item.visible),
                    paint.rect,
                    paint.scissor,
                    paint.opacity,
                    item.x,
                    baseline_y,
                    out,
                );
            }
            InlineMixedItem::Math {
                child,
                expr,
                x,
                layout,
                visible,
            } => {
                let math_rect = Rect::new(
                    paint.rect.x + x,
                    baseline_y - layout.ascent,
                    layout.width,
                    layout.height(),
                );
                if selection_overlap(paint.selected, &visible).is_some() {
                    push_selection_band_rect(
                        paint.parent,
                        out,
                        math_rect,
                        paint.scissor,
                        paint.opacity,
                    );
                }
                push_math_ops(
                    &child,
                    &expr,
                    math_rect,
                    child.font_size * paint.scale,
                    paint.scissor,
                    paint.opacity,
                    out,
                );
            }
        }
    }
}

fn same_inline_text_style(a: &El, b: &El) -> bool {
    a.font_size == b.font_size
        && a.line_height == b.line_height
        && a.font_family == b.font_family
        && a.mono_font_family == b.mono_font_family
        && a.font_weight == b.font_weight
        && a.font_mono == b.font_mono
        && a.text_color == b.text_color
        && a.text_underline == b.text_underline
        && a.text_strikethrough == b.text_strikethrough
        && a.text_link == b.text_link
}

#[allow(clippy::too_many_arguments)]
fn push_inline_text_chunk(
    parent: &El,
    scale: f32,
    child: &El,
    text: &str,
    child_index: usize,
    chunk_index: usize,
    selected: Option<std::ops::Range<usize>>,
    rect: Rect,
    scissor: Option<Rect>,
    opacity: f32,
    x: f32,
    baseline_y: f32,
    out: &mut Vec<DrawOp>,
) {
    let size = child.font_size * scale;
    let glyph_layout = crate::text::metrics::layout_text_with_line_height_and_family(
        text,
        size,
        child.line_height * scale,
        child.font_family,
        child.font_weight,
        child.font_mono,
        child.text_tabular_numerals,
        child.text_letter_spacing * scale,
        TextWrap::NoWrap,
        None,
    );
    let glyph_baseline = glyph_layout
        .lines
        .first()
        .map(|line| line.baseline)
        .unwrap_or_else(|| crate::text::metrics::line_height(size) * 0.75);
    let glyph_rect = Rect::new(
        rect.x + x,
        baseline_y - glyph_baseline,
        glyph_layout.width,
        glyph_layout.height,
    );
    if let Some(selected) = selected {
        let lo = clamp_to_char_boundary(text, selected.start.min(text.len()));
        let hi = clamp_to_char_boundary(text, selected.end.min(text.len()));
        if lo < hi {
            let prefix = &text[..lo];
            let slice = &text[lo..hi];
            let band_x = glyph_rect.x
                + crate::text::metrics::line_width_with_family(
                    prefix,
                    size,
                    child.font_family,
                    child.font_weight,
                    child.font_mono,
                );
            let band_w = crate::text::metrics::line_width_with_family(
                slice,
                size,
                child.font_family,
                child.font_weight,
                child.font_mono,
            );
            push_selection_band_rect(
                parent,
                out,
                Rect::new(band_x, glyph_rect.y, band_w, glyph_rect.h),
                scissor,
                opacity,
            );
        }
    }
    let color = opaque(child.text_color.unwrap_or(tokens::FOREGROUND), opacity);
    out.push(DrawOp::GlyphRun {
        id: format!(
            "{}.inline-text.{child_index}.{chunk_index}",
            parent.computed_id
        )
        .into(),
        rect: glyph_rect,
        scissor,
        shader: ShaderHandle::Stock(StockShader::Text),
        color,
        text: text.to_string(),
        size,
        line_height: child.line_height * scale,
        family: child.font_family,
        mono_family: child.mono_font_family,
        weight: child.font_weight,
        mono: child.font_mono,
        wrap: TextWrap::NoWrap,
        anchor: TextAnchor::Start,
        layout: glyph_layout,
        underline: child.text_underline || child.text_link.is_some(),
        strikethrough: child.text_strikethrough,
        link: child.text_link.clone(),
        tabular_numerals: child.text_tabular_numerals,
        letter_spacing: child.text_letter_spacing * scale,
    });
}

fn inline_text_chunks(text: &str) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut start = 0;
    let mut last_space = None;
    for (i, ch) in text.char_indices() {
        let is_space = ch.is_whitespace();
        match last_space {
            None => last_space = Some(is_space),
            Some(prev) if prev != is_space => {
                chunks.push(&text[start..i]);
                start = i;
                last_space = Some(is_space);
            }
            _ => {}
        }
    }
    if start < text.len() {
        chunks.push(&text[start..]);
    }
    chunks
}

fn inline_text_chunk_paint_metrics(child: &El, text: &str, scale: f32) -> (f32, f32, f32) {
    let size = child.font_size * scale;
    let layout = crate::text::metrics::layout_text_with_line_height_and_family(
        text,
        size,
        child.line_height * scale,
        child.font_family,
        child.font_weight,
        child.font_mono,
        child.text_tabular_numerals,
        child.text_letter_spacing * scale,
        TextWrap::NoWrap,
        None,
    );
    (layout.width, size * 0.82, size * 0.22)
}

fn inline_child_paint_metrics(child: &El, scale: f32) -> (f32, f32, f32) {
    match child.kind {
        Kind::Text => {
            inline_text_chunk_paint_metrics(child, child.text.as_deref().unwrap_or(""), scale)
        }
        Kind::Math => {
            if let Some(expr) = &child.math {
                let layout =
                    crate::math::layout_math(expr, child.font_size * scale, child.math_display);
                (layout.width, layout.ascent, layout.descent)
            } else {
                (0.0, 0.0, 0.0)
            }
        }
        _ => (0.0, 0.0, 0.0),
    }
}

/// Active when the user is actively dragging this scrollable's thumb
/// or the pointer is hovering anywhere inside its track (the
/// generous-hitbox column on the right). Hover is computed against
/// the *un-translated* track rect since the pointer position is
/// captured pre-translate.
fn thumb_is_active(n: &El, ui_state: &UiState) -> bool {
    if let Some(drag) = ui_state.scroll.thumb_drag.as_ref()
        && *drag.scroll_id == *n.computed_id
    {
        return true;
    }
    if let (Some((px, py)), Some(track)) = (
        ui_state.pointer_pos,
        ui_state.scroll.thumb_tracks.get(&*n.computed_id),
    ) {
        return track.contains(px, py);
    }
    false
}

/// Walk an Inlines paragraph's children and produce source-order
/// (text, RunStyle) tuples. Each `Kind::Text` child contributes one
/// run carrying its `font_weight`, `text_italic`, `font_mono`, and
/// `text_color`. `Kind::HardBreak` contributes a `\n` run with default
/// styling — cosmic-text turns the newline into a line break during
/// shaping, so style doesn't matter (no glyph is emitted).
pub(crate) fn collect_inline_runs(node: &El, opacity: f32) -> Vec<(String, RunStyle)> {
    let mut runs: Vec<(String, RunStyle)> = Vec::with_capacity(node.children.len());
    for c in &node.children {
        match c.kind {
            Kind::Text => {
                if let Some(text) = &c.text {
                    let color = opaque(c.text_color.unwrap_or(tokens::FOREGROUND), opacity);
                    let mut style = RunStyle::new(c.font_weight, color)
                        .family(c.font_family)
                        .mono_family(c.mono_font_family);
                    if c.text_italic {
                        style = style.italic();
                    }
                    if c.font_mono {
                        style = style.mono();
                    }
                    if let Some(bg) = &c.text_bg {
                        style = style.with_bg(opaque(**bg, opacity));
                    }
                    if let Some(url) = &c.text_link {
                        // .with_link sets color + underline; do it
                        // before the standalone underline / strike
                        // checks so an explicit `.underline()` on a
                        // link is a no-op rather than re-stomping.
                        style = style.with_link(url.clone());
                        // `with_link` set the link colour over the
                        // faded one; fade it again.
                        style.color = opaque(style.color, opacity);
                    }
                    if c.text_underline {
                        style = style.underline();
                    }
                    if c.text_strikethrough {
                        style = style.strikethrough();
                    }
                    if c.text_tabular_numerals {
                        style = style.tabular_numerals();
                    }
                    if c.text_letter_spacing != 0.0 {
                        style = style.with_letter_spacing(c.text_letter_spacing);
                    }
                    runs.push((text.clone(), style));
                }
            }
            Kind::HardBreak => {
                runs.push((
                    "\n".to_string(),
                    RunStyle::new(FontWeight::Regular, tokens::FOREGROUND),
                ));
            }
            _ => {}
        }
    }
    runs
}

/// Pick the dominant font size for the paragraph's attributed
/// layout (used by SVG and lint). Mirrors the layout
/// pass's `inline_paragraph_size` heuristic — max across text
/// children, falling back to the parent's own `font_size`.
fn inline_paragraph_font_size(node: &El) -> f32 {
    let mut size: f32 = node.font_size;
    for c in &node.children {
        if matches!(c.kind, Kind::Text) {
            size = size.max(c.font_size);
        }
    }
    size
}

fn inline_paragraph_line_height(node: &El) -> f32 {
    let mut line_height: f32 = node.line_height;
    let mut max_size: f32 = node.font_size;
    for c in &node.children {
        if matches!(c.kind, Kind::Text) && c.font_size >= max_size {
            max_size = c.font_size;
            line_height = c.line_height;
        }
    }
    line_height
}

#[allow(clippy::too_many_arguments)]
fn push_selection_bands_for_inlines(
    n: &El,
    ui_state: &UiState,
    out: &mut Vec<DrawOp>,
    glyph_rect: Rect,
    scissor: Option<Rect>,
    opacity: f32,
    visible: &str,
    font_size: f32,
    line_height: f32,
) {
    let Some((lo, hi)) = selection_range_for_node(n, ui_state, visible.len()) else {
        return;
    };

    let mut lines = vec![InlineSelectionLine::default()];
    let mut visible_cursor = 0usize;
    for child in &n.children {
        match child.kind {
            Kind::Text => {
                let Some(text) = child.text.as_deref() else {
                    continue;
                };
                for segment in text.split_inclusive('\n') {
                    let (segment, hard_break) = segment
                        .strip_suffix('\n')
                        .map(|line| (line, true))
                        .unwrap_or((segment, false));
                    if !segment.is_empty() {
                        let line_index = lines.len() - 1;
                        let x = lines[line_index].width;
                        let width = inline_selection_run_width(child, segment, font_size);
                        let end = visible_cursor + segment.len();
                        lines[line_index].runs.push(InlineSelectionRun {
                            child: child.clone(),
                            text: segment.to_string(),
                            visible: visible_cursor..end,
                            x,
                        });
                        lines[line_index].width += width;
                        visible_cursor = end;
                    }
                    if hard_break {
                        visible_cursor += "\n".len();
                        lines.push(InlineSelectionLine::default());
                    }
                }
            }
            Kind::HardBreak => {
                visible_cursor += "\n".len();
                lines.push(InlineSelectionLine::default());
            }
            _ => {}
        }
    }

    for (line_index, line) in lines.into_iter().enumerate() {
        let line_x = match n.text_align {
            TextAlign::Start => 0.0,
            TextAlign::Center => (glyph_rect.w - line.width).max(0.0) * 0.5,
            TextAlign::End => (glyph_rect.w - line.width).max(0.0),
        };
        let line_y = line_index as f32 * line_height;
        for run in line.runs {
            let Some(selected) = selection_overlap(Some(&(lo..hi)), &run.visible) else {
                continue;
            };
            let lo = clamp_to_char_boundary(&run.text, selected.start.min(run.text.len()));
            let hi = clamp_to_char_boundary(&run.text, selected.end.min(run.text.len()));
            if lo >= hi {
                continue;
            }
            let prefix = &run.text[..lo];
            let slice = &run.text[lo..hi];
            let band_x = glyph_rect.x
                + line_x
                + run.x
                + inline_selection_run_width(&run.child, prefix, font_size);
            let band_w = inline_selection_run_width(&run.child, slice, font_size);
            push_selection_band_rect(
                n,
                out,
                Rect::new(band_x, glyph_rect.y + line_y, band_w, line_height),
                scissor,
                opacity,
            );
        }
    }
}

#[derive(Default)]
struct InlineSelectionLine {
    width: f32,
    runs: Vec<InlineSelectionRun>,
}

struct InlineSelectionRun {
    child: El,
    text: String,
    visible: std::ops::Range<usize>,
    x: f32,
}

fn inline_selection_run_width(child: &El, text: &str, font_size: f32) -> f32 {
    text_metrics::line_width_with_family(
        text,
        font_size,
        child.font_family,
        child.font_weight,
        child.font_mono,
    )
}

#[allow(clippy::too_many_arguments)]
fn push_selection_bands_for_text(
    n: &El,
    ui_state: &UiState,
    out: &mut Vec<DrawOp>,
    glyph_rect: Rect,
    scissor: Option<Rect>,
    opacity: f32,
    display: &str,
    font_size: f32,
    family: FontFamily,
    weight: FontWeight,
    wrap: TextWrap,
) {
    // Selection band — emit behind the glyph run when this leaf is
    // selectable, keyed, and (part of) its bytes fall inside the active
    // selection range. Source-backed rich text passes its visible text
    // here, while copy routes through the source mapping.
    if n.selectable
        && let Some(key) = &n.key
        && let Some((lo, hi)) = crate::selection::slice_for_leaf(
            &ui_state.current_selection,
            &ui_state.selection.order,
            key,
            display.len(),
        )
    {
        let rects = text_metrics::selection_rects_with_family(
            display,
            lo,
            hi,
            font_size,
            family,
            weight,
            wrap,
            match wrap {
                TextWrap::NoWrap => None,
                TextWrap::Wrap => Some(glyph_rect.w),
            },
        );
        for (rx, ry, rw, rh) in rects {
            let band = Rect::new(glyph_rect.x + rx, glyph_rect.y + ry, rw, rh);
            let mut band_uniforms = UniformBlock::new();
            band_uniforms.insert(
                "fill",
                UniformValue::Color(opaque(tokens::SELECTION_BG, opacity)),
            );
            band_uniforms.insert("radius", UniformValue::F32(2.0));
            band_uniforms.insert("inner_rect", inner_rect_uniform(band));
            out.push(DrawOp::Quad {
                id: format!("{}.selection-band", n.computed_id).into(),
                rect: band,
                scissor,
                shader: ShaderHandle::Stock(StockShader::RoundedRect),
                uniforms: band_uniforms,
            });
        }
    }
}

fn effective_text_family(n: &El) -> FontFamily {
    if n.font_mono {
        n.mono_font_family
    } else {
        n.font_family
    }
}

fn selection_range_for_node(
    n: &El,
    ui_state: &UiState,
    visible_len: usize,
) -> Option<(usize, usize)> {
    let key = n.key.as_ref()?;
    crate::selection::slice_for_leaf(
        &ui_state.current_selection,
        &ui_state.selection.order,
        key,
        visible_len,
    )
}

fn selection_overlap(
    selected: Option<&std::ops::Range<usize>>,
    item: &std::ops::Range<usize>,
) -> Option<std::ops::Range<usize>> {
    let selected = selected?;
    let start = selected.start.max(item.start);
    let end = selected.end.min(item.end);
    if start < end {
        Some((start - item.start)..(end - item.start))
    } else {
        None
    }
}

fn push_selection_band_rect(
    n: &El,
    out: &mut Vec<DrawOp>,
    rect: Rect,
    scissor: Option<Rect>,
    opacity: f32,
) {
    let mut band_uniforms = UniformBlock::new();
    band_uniforms.insert(
        "fill",
        UniformValue::Color(opaque(tokens::SELECTION_BG, opacity)),
    );
    band_uniforms.insert("radius", UniformValue::F32(4.0));
    band_uniforms.insert("inner_rect", inner_rect_uniform(rect));
    out.push(DrawOp::Quad {
        id: format!("{}.selection-band", n.computed_id).into(),
        rect,
        scissor,
        shader: ShaderHandle::Stock(StockShader::RoundedRect),
        uniforms: band_uniforms,
    });
}

fn push_atomic_selection_band(
    n: &El,
    ui_state: &UiState,
    out: &mut Vec<DrawOp>,
    rect: Rect,
    scissor: Option<Rect>,
    opacity: f32,
    visible_len: usize,
) {
    if visible_len == 0 {
        return;
    }
    if n.selectable
        && let Some(key) = &n.key
        && crate::selection::slice_for_leaf(
            &ui_state.current_selection,
            &ui_state.selection.order,
            key,
            visible_len,
        )
        .is_some()
    {
        push_selection_band_rect(n, out, rect, scissor, opacity);
    }
}

fn clamp_to_char_boundary(text: &str, byte: usize) -> usize {
    let mut byte = byte.min(text.len());
    while byte > 0 && !text.is_char_boundary(byte) {
        byte -= 1;
    }
    byte
}

#[allow(clippy::too_many_arguments)]
fn push_text_area_editor_overlay(
    n: &El,
    ui_state: &UiState,
    theme: &Theme,
    out: &mut Vec<DrawOp>,
    rect: Rect,
    scissor: Option<Rect>,
    opacity: f32,
    focus_envelope: f32,
    font_size: f32,
    weight: FontWeight,
) {
    let (Some(key), Some(value)) = (n.text_link.as_deref(), n.tooltip_text()) else {
        return;
    };
    let Some(view) = ui_state.current_selection.within(key) else {
        return;
    };
    match n.kind {
        Kind::Custom(TEXT_AREA_SELECTION_LAYER) => {
            if view.is_collapsed() {
                return;
            }
            let (lo, hi) = view.ordered();
            let rects = text_metrics::selection_rects(
                value,
                lo.min(value.len()),
                hi.min(value.len()),
                font_size,
                weight,
                TextWrap::Wrap,
                Some(rect.w.max(1.0)),
            );
            let fill = theme
                .resolve(tokens::SELECTION_BG_UNFOCUSED)
                .mix(theme.resolve(tokens::SELECTION_BG), focus_envelope);
            for (i, (rx, ry, rw, rh)) in rects.into_iter().enumerate() {
                let band = Rect::new(rect.x + rx, rect.y + ry, rw, rh);
                let mut uniforms = UniformBlock::new();
                uniforms.insert("fill", UniformValue::Color(opaque(fill, opacity)));
                uniforms.insert("radius", UniformValue::F32(2.0));
                uniforms.insert("inner_rect", inner_rect_uniform(band));
                out.push(DrawOp::Quad {
                    id: format!("{}.selection-band.{i}", n.computed_id).into(),
                    rect: band,
                    scissor,
                    shader: ShaderHandle::Stock(StockShader::RoundedRect),
                    uniforms,
                });
            }
        }
        Kind::Custom(TEXT_AREA_CARET_LAYER) => {
            let head = view.head.min(value.len());
            let (x, y) = text_metrics::caret_xy(
                value,
                head,
                font_size,
                weight,
                TextWrap::Wrap,
                Some(rect.w.max(1.0)),
            );
            let caret = Rect::new(rect.x + x, rect.y + y, 2.0, n.line_height);
            let mut uniforms = UniformBlock::new();
            uniforms.insert(
                "fill",
                UniformValue::Color(opaque(theme.resolve(tokens::FOREGROUND), opacity)),
            );
            uniforms.insert("radius", UniformValue::F32(1.0));
            uniforms.insert("inner_rect", inner_rect_uniform(caret));
            out.push(DrawOp::Quad {
                id: format!("{}.caret", n.computed_id).into(),
                rect: caret,
                scissor,
                shader: ShaderHandle::Stock(StockShader::RoundedRect),
                uniforms,
            });
        }
        _ => {}
    }
}

/// Cascading paint-space transform: uniform scale then offset,
/// `map(p) = p * s + d`. Ancestor `translate`s compose additively and
/// ancestor `scale`s compose about the scaling node's transformed
/// centre, so a parent's zoom carries its whole subtree — CSS
/// `transform: scale()` semantics. Layout rects are untouched; this is
/// purely how paint maps them to screen.
///
/// Hit-testing walks the tree with the same transform
/// ([`Self::enter`]), so a press lands on what is drawn.
#[derive(Copy, Clone, PartialEq)]
pub(crate) struct PaintXf {
    pub(crate) s: f32,
    dx: f32,
    dy: f32,
}

impl PaintXf {
    pub(crate) const IDENTITY: Self = Self {
        s: 1.0,
        dx: 0.0,
        dy: 0.0,
    };

    fn is_identity(self) -> bool {
        self == Self::IDENTITY
    }

    /// The transform `n` and its subtree paint through, given the one
    /// its parent passed down: `n`'s own `translate`, then its `scale`
    /// about the centre of its translated rect.
    pub(crate) fn enter(self, n: &El) -> Self {
        let xf = self.then_translate(n.translate);
        if n.scale == 1.0 {
            xf
        } else {
            let r = xf.map_rect(n.computed_rect);
            xf.then_scale_about((r.center_x(), r.center_y()), n.scale)
        }
    }

    /// Compose a node's own `translate` under this transform:
    /// `map'(p) = map(p + t)`.
    fn then_translate(self, t: (f32, f32)) -> Self {
        Self {
            s: self.s,
            dx: self.dx + self.s * t.0,
            dy: self.dy + self.s * t.1,
        }
    }

    /// Compose a node's own `scale` about `pivot` (in *mapped* space):
    /// `map'(p) = pivot + k * (map(p) - pivot)`.
    fn then_scale_about(self, pivot: (f32, f32), k: f32) -> Self {
        Self {
            s: self.s * k,
            dx: pivot.0 + k * (self.dx - pivot.0),
            dy: pivot.1 + k * (self.dy - pivot.1),
        }
    }

    pub(crate) fn map_rect(self, r: Rect) -> Rect {
        if self.is_identity() {
            return r;
        }
        Rect::new(
            r.x * self.s + self.dx,
            r.y * self.s + self.dy,
            r.w * self.s,
            r.h * self.s,
        )
    }
}

/// Combine an element's explicit `paint_overflow` with the implicit
/// halo a non-zero `shadow` and / or `stroke` needs around the layout
/// rect. The shadow's per-side reach comes from the same elevation
/// recipe table the shader renders with
/// ([`crate::paint::shadow::shadow_extents`]), so the painted quad is
/// exactly as large as the softened, offset-down silhouette needs.
/// Stroke straddles the boundary — its outside half
/// (`stroke_width*0.5`) plus the AA tail (≈1 px) lives just outside the
/// layout rect, so the painted quad needs that much room on every side
/// or the cardinal pixels of curved boundaries (the radio indicator's
/// circle, switch thumb, …) get clipped and the shape looks flattened
/// at top / bottom / left / right. Per-side max with the user's
/// `paint_overflow` so a ring outset + shadow + stroke on the
/// same node all fit.
fn combined_overflow(
    paint_overflow: Sides,
    shadow: f32,
    stroke_width: f32,
    focus_width: f32,
) -> Sides {
    let stroke_halo = if stroke_width > 0.0 {
        stroke_width * 0.5 + 1.0
    } else {
        0.0
    };
    let halo = stroke_halo.max(focus_width);
    let stroked = if halo > 0.0 {
        Sides {
            left: paint_overflow.left.max(halo),
            right: paint_overflow.right.max(halo),
            top: paint_overflow.top.max(halo),
            bottom: paint_overflow.bottom.max(halo),
        }
    } else {
        paint_overflow
    };
    if shadow <= 0.0 {
        return stroked;
    }
    let (sides, top, bottom) = crate::paint::shadow::shadow_extents(shadow);
    Sides {
        left: stroked.left.max(sides),
        right: stroked.right.max(sides),
        top: stroked.top.max(top),
        bottom: stroked.bottom.max(bottom),
    }
}

/// Hand a surface quad the node's resolved opacity, for what its
/// shader paints without a colour uniform to carry it — the stock
/// drop shadow, a custom shader's own output. Left out at full
/// opacity, which is what the instance defaults to. A uniform of
/// that name the author set on a custom shader is theirs and stays.
fn insert_opacity(uniforms: &mut UniformBlock, opacity: f32) {
    if (opacity - 1.0).abs() >= f32::EPSILON {
        uniforms
            .entry("opacity")
            .or_insert(UniformValue::F32(opacity.clamp(0.0, 1.0)));
    }
}

fn opaque(c: Color, opacity: f32) -> Color {
    if (opacity - 1.0).abs() < f32::EPSILON {
        return c;
    }
    c.with_alpha(c.a * opacity.clamp(0.0, 1.0))
}

/// Project a world-space point to a centred text label inside `scene_rect`,
/// or `None` when it is behind the camera or projects outside the rect.
///
/// This is the reusable seam for **any** scene-anchored label — axis ticks
/// today, point labels / hover tooltips later all funnel through here. It
/// builds a tight, measured [`DrawOp::GlyphRun`] centred on the projected
/// point and clipped to the scene scissor, so labels render on every
/// backend through the normal text pipeline rather than as scene geometry.
/// Project `world` and place a measured text box relative to it per
/// `placement` (with `gap` px of clearance from the point), returning the
/// box rect + the measured layout. `None` for empty text, points behind the
/// camera, or anchors outside the scene rect. No occlusion — that's the
/// caller's gate (so the hover chip, which pre-picks a visible point, can
/// reuse this without the occlude-on-missing fail-safe).
fn project_label(
    camera: &crate::scene::ResolvedCamera,
    scene_rect: Rect,
    world: crate::scene::glam::Vec3,
    text: &str,
    size: f32,
    placement: crate::scene::LabelPlacement,
    gap: f32,
) -> Option<(Rect, text_metrics::TextLayout)> {
    use crate::scene::LabelPlacement as P;
    if text.is_empty() {
        return None;
    }
    let p = camera.project_to_screen(world, scene_rect)?;
    // Cull when the anchor lands outside the scene rect. The scissor would
    // clip a stray label, but culling avoids half-glyphs poking at the edge.
    if p.x < scene_rect.x
        || p.x > scene_rect.x + scene_rect.w
        || p.y < scene_rect.y
        || p.y > scene_rect.y + scene_rect.h
    {
        return None;
    }
    let layout = text_metrics::layout_text(
        text,
        size,
        FontWeight::default(),
        false,
        TextWrap::NoWrap,
        None,
    );
    let w = layout.width.max(1.0);
    let h = layout.height.max(layout.line_height);
    // Position the box per placement; anchor Middle centres text in the box
    // horizontally and the backend vertically centres NoWrap text in rect.h.
    let (x, y) = match placement {
        P::Center => (p.x - w * 0.5, p.y - h * 0.5),
        P::Above => (p.x - w * 0.5, p.y - gap - h),
        P::Below => (p.x - w * 0.5, p.y + gap),
        P::Left => (p.x - gap - w, p.y - h * 0.5),
        P::Right => (p.x + gap, p.y - h * 0.5),
    };
    Some((Rect::new(x, y, w, h), layout))
}

/// Build a centred text [`DrawOp::GlyphRun`] for a measured label box.
fn label_glyph(
    id: String,
    rect: Rect,
    scissor: Option<Rect>,
    color: Color,
    text: &str,
    size: f32,
    layout: text_metrics::TextLayout,
) -> DrawOp {
    glyph_run(id, rect, scissor, color, text, size, layout, false)
}

/// As [`label_glyph`], but shapes digits with tabular figures (`tnum`) so a
/// changing numeric value doesn't jitter as its digits change. Pair with a
/// tabular *measurement* (so positions match) and a fixed right anchor.
#[allow(clippy::too_many_arguments)]
fn glyph_run(
    id: String,
    rect: Rect,
    scissor: Option<Rect>,
    color: Color,
    text: &str,
    size: f32,
    layout: text_metrics::TextLayout,
    tabular: bool,
) -> DrawOp {
    DrawOp::GlyphRun {
        id: id.into(),
        rect,
        scissor,
        shader: ShaderHandle::Stock(StockShader::Text),
        color,
        text: text.to_string(),
        size,
        line_height: layout.line_height,
        family: FontFamily::default(),
        mono_family: FontFamily::default(),
        weight: FontWeight::default(),
        mono: false,
        wrap: TextWrap::NoWrap,
        anchor: TextAnchor::Middle,
        layout,
        underline: false,
        strikethrough: false,
        link: None,
        tabular_numerals: tabular,
        letter_spacing: 0.0,
    }
}

#[allow(clippy::too_many_arguments)]
fn scene_label(
    camera: &crate::scene::ResolvedCamera,
    scene_rect: Rect,
    scissor: Option<Rect>,
    world: crate::scene::glam::Vec3,
    text: &str,
    color: Color,
    size: f32,
    id: String,
    placement: crate::scene::LabelPlacement,
    gap: f32,
    occluder: Option<&crate::scene::SceneDepthMap>,
) -> Option<DrawOp> {
    // Depth-occlude against the (frame-late) scene depth map: hide anchors
    // behind solid geometry, and hide *every* label until a map exists — the
    // fail-safe that prevents a flash of labels punching through the scene.
    if occluder.is_none_or(|m| m.occludes(world)) {
        return None;
    }
    let (rect, layout) = project_label(camera, scene_rect, world, text, size, placement, gap)?;
    Some(label_glyph(id, rect, scissor, color, text, size, layout))
}

/// A data-space reference for one axis: the centre of the data span in
/// scale space, mapped back to data space — a *stable* origin (it tracks the
/// data, not the view), so panning/zooming only moves the plot camera and
/// the lowered geometry never re-uploads. `0.0` when the axis has no data.
fn axis_origin(bounds: Option<(f64, f64)>, scale: crate::plot::Scale) -> f64 {
    match bounds {
        Some((lo, hi)) => scale.inverse((scale.forward(lo) + scale.forward(hi)) * 0.5),
        None => 0.0,
    }
}

/// Push a flat filled rect (gridline / background) as a stock rounded-rect
/// quad with zero radius.
fn push_fill(out: &mut Vec<DrawOp>, id: String, rect: Rect, scissor: Option<Rect>, color: Color) {
    if rect.w <= 0.0 || rect.h <= 0.0 {
        return;
    }
    let mut uniforms = UniformBlock::new();
    uniforms.insert("fill", UniformValue::Color(color));
    uniforms.insert(
        "stroke",
        UniformValue::Color(Color::srgb_linear(0.0, 0.0, 0.0, 0.0)),
    );
    uniforms.insert("stroke_width", UniformValue::F32(0.0));
    uniforms.insert("radius", UniformValue::F32(0.0));
    uniforms.insert("inner_rect", inner_rect_uniform(rect));
    out.push(DrawOp::Quad {
        id: id.into(),
        rect,
        scissor,
        shader: ShaderHandle::Stock(StockShader::RoundedRect),
        uniforms,
    });
}

/// Emit a 2D [`plot()`](crate::tree::plot): the orthographic data layer
/// (reusing `DrawOp::Scene3D` — a degenerate, z=0 scene) plus gridlines,
/// tick labels, and axis titles drawn around the data rect. See
/// `docs/PLOT2D_PLAN.md`.
#[allow(clippy::too_many_arguments)]
fn push_plot(
    spec: &crate::plot::PlotSpec,
    id: &str,
    node_inner: Rect,
    own_scissor: Option<Rect>,
    ui_state: &UiState,
    opacity: f32,
    out: &mut Vec<DrawOp>,
) {
    use crate::plot::lower::{lower_line, lower_scatter, step_points};
    use crate::plot::resolve;
    use crate::plot::spec::Mark;
    use crate::scene::glam::{Mat4, Vec2};
    use crate::scene::style::{GridPlanes, LinePattern, LineStyle, PointStyle, SizeMode};
    use crate::scene::{LineDraw, PointDraw, ResolvedCamera, Scene3DData};

    // A lane plot renders through its own path: same data layer, but Y is
    // the band stack (lane labels + separators instead of numeric ticks).
    if spec.is_lane_plot() {
        return push_lane_plot(spec, id, node_inner, own_scissor, ui_state, opacity, out);
    }

    // Prefer the view + data rect the prepare pass resolved (interactive
    // path); fall back to an inline resolve for headless / bundle rendering
    // where `prepare_plots` didn't run.
    let view = ui_state
        .plot_view(id)
        .unwrap_or_else(|| resolve::resolve_view(spec, None, spec.x_autoscale, spec.y_autoscale));
    let data_rect = ui_state
        .plot_metrics(id)
        .map(|m| m.data_rect)
        .unwrap_or_else(|| resolve::data_rect(node_inner, resolve::left_gutter(spec, &view)));
    if data_rect.w <= 0.0 || data_rect.h <= 0.0 {
        return;
    }
    let xs = spec.x.scale;
    let ys = spec.y.scale;
    let data_scissor = intersect_scissor(own_scissor, data_rect);

    // Background + gridlines paint behind the data layer (the Scene3D
    // texture is transparent except where marks draw).
    if let Some(bg) = spec.style.background {
        push_fill(
            out,
            format!("{id}.plot-bg"),
            data_rect,
            data_scissor,
            opaque(bg, opacity),
        );
    }
    if spec.style.grid {
        let grid_color = opaque(crate::tokens::BORDER, opacity * 0.7);
        for (i, t) in xs
            .ticks((view.x.min, view.x.max), 8)
            .into_iter()
            .enumerate()
        {
            let sx = view.project((t.value, view.y.min), xs, ys, data_rect).0;
            push_fill(
                out,
                format!("{id}.grid-x.{i}"),
                Rect::new(sx, data_rect.y, 1.0, data_rect.h),
                data_scissor,
                grid_color,
            );
        }
        for (i, t) in ys
            .ticks((view.y.min, view.y.max), 6)
            .into_iter()
            .enumerate()
        {
            let sy = view.project((view.x.min, t.value), xs, ys, data_rect).1;
            push_fill(
                out,
                format!("{id}.grid-y.{i}"),
                Rect::new(data_rect.x, sy, data_rect.w, 1.0),
                data_scissor,
                grid_color,
            );
        }
    }

    // The data layer: stable per-axis origins (data-centred), camera framing
    // the current view window, marks lowered to scene geometry.
    let bounds = resolve::data_bounds(spec);
    let origin = (axis_origin(bounds.x, xs), axis_origin(bounds.y, ys));
    let half_w = (((xs.forward(view.x.max) - xs.forward(view.x.min)) * 0.5).abs() as f32).max(1e-6);
    let half_h = (((ys.forward(view.y.max) - ys.forward(view.y.min)) * 0.5).abs() as f32).max(1e-6);
    let cx = (xs.map(view.x.min, origin.0) + xs.map(view.x.max, origin.0)) * 0.5;
    let cy = (ys.map(view.y.min, origin.1) + ys.map(view.y.max, origin.1)) * 0.5;
    let camera = ResolvedCamera::orthographic(Vec2::new(cx, cy), half_w, half_h);

    let mut points: Vec<PointDraw> = Vec::new();
    let mut lines: Vec<LineDraw> = Vec::new();
    for (i, mark) in spec.marks.iter().enumerate() {
        match mark {
            Mark::Line(m) => {
                let color = m
                    .color
                    .unwrap_or_else(|| crate::plot::palette::series_color(i));
                let (samples, _) = m.series.snapshot();
                // Library-side decimation (dump-everything path): reduce to
                // the pixel budget over the visible window. Step curves use
                // the M4 variant (first/min/max/last per column) so the
                // level entering and leaving each column survives; linear
                // lines keep the two-point min/max envelope.
                let decimated;
                let pts: &[crate::plot::Sample] = match spec.downsample {
                    Some(crate::plot::Decimation::MinMax) => {
                        let window = (view.x.min, view.x.max);
                        let budget = data_rect.w.max(1.0) as usize;
                        decimated = if m.curve.is_step() {
                            crate::plot::decimate::m4(&samples, window, budget)
                        } else {
                            crate::plot::decimate::minmax(&samples, window, budget)
                        };
                        &decimated
                    }
                    None => &samples,
                };
                // Step curves expand to their square-edged polyline (holds +
                // risers, collinear runs merged) and reuse the line lowering.
                let stepped;
                let pts = if m.curve.is_step() {
                    stepped = step_points(pts, m.curve, xs);
                    &stepped
                } else {
                    pts
                };
                let lowered = lower_line(pts, xs, ys, origin, color);
                // Skip empty batches: a window zoomed/panned onto an x-range
                // with no samples lowers to zero segments, and an empty
                // instance buffer can't be drawn (it would panic at slice).
                if !lowered.segments.segments.is_empty() {
                    lines.push(LineDraw {
                        geometry: crate::scene::LinesHandle::new(lowered.segments),
                        transform: Mat4::IDENTITY,
                        style: LineStyle {
                            width: m.width,
                            pattern: LinePattern::Solid,
                            size_mode: SizeMode::ScreenSpace,
                        },
                    });
                }
                // Round join/cap discs sized to the line width.
                if !lowered.joins.points.is_empty() {
                    points.push(PointDraw {
                        geometry: crate::scene::PointsHandle::new(lowered.joins),
                        transform: Mat4::IDENTITY,
                        style: PointStyle {
                            size: m.width,
                            shape: crate::scene::style::PointShape::Circle,
                            size_mode: SizeMode::ScreenSpace,
                        },
                        labels: None,
                        line_joins: true,
                    });
                }
            }
            Mark::Scatter(m) => {
                let color = m
                    .color
                    .unwrap_or_else(|| crate::plot::palette::series_color(i));
                let (samples, _) = m.series.snapshot();
                let pd = lower_scatter(&samples, xs, ys, origin, color);
                if !pd.points.is_empty() {
                    points.push(PointDraw {
                        geometry: crate::scene::PointsHandle::new(pd),
                        transform: Mat4::IDENTITY,
                        style: PointStyle {
                            size: m.size,
                            shape: m.shape,
                            size_mode: SizeMode::ScreenSpace,
                        },
                        labels: None,
                        line_joins: false,
                    });
                }
            }
        }
    }

    let mut style = crate::scene::SceneStyle {
        show_axes: false,
        background: None,
        msaa_samples: spec.style.msaa_samples.clamp(1, 4),
        ..crate::scene::SceneStyle::default()
    };
    style.grid.planes = GridPlanes::NONE;

    let scene = std::sync::Arc::new(Scene3DData {
        meshes: Vec::new(),
        points,
        lines,
        camera,
        lights: crate::scene::LightRig::default(),
        style,
        capture_depth: false,
    });
    out.push(DrawOp::Scene3D {
        id: id.to_string().into(),
        rect: data_rect,
        scissor: data_scissor,
        scene,
        opacity: opacity.clamp(0.0, 1.0),
    });

    // Tick labels + axis titles, on top of the data layer (themed text via
    // the normal pipeline — crisp on every backend, including the SVG
    // fallback where the data layer degrades to a placeholder).
    let label_color = opaque(crate::tokens::MUTED_FOREGROUND, opacity);
    let label_scissor = intersect_scissor(own_scissor, node_inner);
    let size = 11.0;
    // X tick labels below the data rect.
    for (i, t) in xs
        .ticks((view.x.min, view.x.max), 8)
        .into_iter()
        .enumerate()
    {
        let sx = view.project((t.value, view.y.min), xs, ys, data_rect).0;
        if let Some(op) = centered_label(
            format!("{id}.xtick.{i}"),
            &t.label,
            sx,
            data_rect.y + data_rect.h + 4.0,
            label_scissor,
            label_color,
            size,
            HLabelAnchor::Center,
        ) {
            out.push(op);
        }
    }
    // Y tick labels left of the data rect, right-aligned to the axis.
    for (i, t) in ys
        .ticks((view.y.min, view.y.max), 6)
        .into_iter()
        .enumerate()
    {
        let sy = view.project((view.x.min, t.value), xs, ys, data_rect).1;
        if let Some(op) = centered_label(
            format!("{id}.ytick.{i}"),
            &t.label,
            data_rect.x - 6.0,
            sy,
            label_scissor,
            label_color,
            size,
            HLabelAnchor::Right,
        ) {
            out.push(op);
        }
    }
    // Axis titles (horizontal for V1; rotated Y title is a later refinement).
    if let Some(title) = &spec.x.title
        && let Some(op) = centered_label(
            format!("{id}.xtitle"),
            title,
            data_rect.x + data_rect.w * 0.5,
            data_rect.y + data_rect.h + 16.0,
            label_scissor,
            opaque(crate::tokens::FOREGROUND, opacity),
            size,
            HLabelAnchor::Center,
        )
    {
        out.push(op);
    }
    if let Some(title) = &spec.y.title
        && let Some(op) = centered_label(
            format!("{id}.ytitle"),
            title,
            node_inner.x + 4.0,
            node_inner.y + 2.0,
            label_scissor,
            opaque(crate::tokens::FOREGROUND, opacity),
            size,
            HLabelAnchor::Left,
        )
    {
        out.push(op);
    }

    // Legend, in the configured corner of the data rect.
    push_legend(spec, id, data_rect, label_scissor, opacity, out);

    // Active box-zoom selection band.
    if let Some(band) = ui_state.plot_zoom_band(id) {
        push_zoom_band(id, band, data_rect, data_scissor, opacity, out);
    }

    // Crosshair + nearest-sample readout. When the cursor is over the data
    // rect, snap a vertical rule to the nearest sample (by x) across all
    // series, mark it, and show a value chip — the TSDB scrubbing readout.
    if spec.crosshair
        && let Some((px, py)) = ui_state.pointer_pos
        && data_rect.contains(px, py)
    {
        push_plot_crosshair(
            id,
            spec,
            view,
            xs,
            ys,
            data_rect,
            label_scissor,
            opacity,
            px,
            py,
            out,
        );
    }
}

/// Emit the active box-zoom selection band: a translucent rubber-band over
/// the swept span (full-height for an X selection, full-width for Y), with
/// a thin leading/trailing edge for definition.
fn push_zoom_band(
    id: &str,
    band: Rect,
    data_rect: Rect,
    data_scissor: Option<Rect>,
    opacity: f32,
    out: &mut Vec<DrawOp>,
) {
    push_fill(
        out,
        format!("{id}.zoom-band"),
        band,
        data_scissor,
        opaque(crate::tokens::SELECTION_BG, opacity),
    );
    let edge = opaque(crate::tokens::SELECTION_BG.with_alpha(0.9), opacity);
    let vertical = band.h >= data_rect.h - 0.5; // X selection spans full height
    if vertical {
        push_fill(
            out,
            format!("{id}.zoom-edge0"),
            Rect::new(band.x, band.y, 1.0, band.h),
            data_scissor,
            edge,
        );
        push_fill(
            out,
            format!("{id}.zoom-edge1"),
            Rect::new(band.x + band.w - 1.0, band.y, 1.0, band.h),
            data_scissor,
            edge,
        );
    } else {
        push_fill(
            out,
            format!("{id}.zoom-edge0"),
            Rect::new(band.x, band.y, band.w, 1.0),
            data_scissor,
            edge,
        );
        push_fill(
            out,
            format!("{id}.zoom-edge1"),
            Rect::new(band.x, band.y + band.h - 1.0, band.w, 1.0),
            data_scissor,
            edge,
        );
    }
}

/// Resolve a lane plot to draw ops: the same reused-scene data layer as
/// [`push_plot`], but the vertical axis is the **band stack** — each lane's
/// samples normalize into its stack-space band ([`lane_norm_y`]
/// (crate::plot::resolve::lane_norm_y)), the Y chrome becomes lane labels
/// (in the left gutter) + hairline separators, and lanes wholly outside
/// the stack window are skipped before decimation and lowering, so cost
/// scales with *visible* lanes.
fn push_lane_plot(
    spec: &crate::plot::PlotSpec,
    id: &str,
    node_inner: Rect,
    own_scissor: Option<Rect>,
    ui_state: &UiState,
    opacity: f32,
    out: &mut Vec<DrawOp>,
) {
    use crate::plot::lower::{lower_line, lower_scatter, step_points};
    use crate::plot::resolve;
    use crate::plot::spec::Mark;
    use crate::scene::glam::{Mat4, Vec2};
    use crate::scene::style::{GridPlanes, LinePattern, LineStyle, PointStyle, SizeMode};
    use crate::scene::{LineDraw, PointDraw, ResolvedCamera, Scene3DData};

    let xs = spec.x.scale;
    let ys = crate::plot::Scale::linear(); // stack space is linear

    // Prefer what the prepare pass resolved; fall back to an inline resolve
    // for headless / bundle rendering where `prepare_plots` didn't run.
    let data_rect = ui_state
        .plot_metrics(id)
        .map(|m| m.data_rect)
        .unwrap_or_else(|| resolve::data_rect(node_inner, resolve::lane_gutter(spec)));
    let view = ui_state
        .plot_view(id)
        .unwrap_or_else(|| resolve::resolve_lane_view(spec, None, spec.x_autoscale, data_rect.h));
    if data_rect.w <= 0.0 || data_rect.h <= 0.0 {
        return;
    }
    let data_scissor = intersect_scissor(own_scissor, data_rect);
    let label_scissor = intersect_scissor(own_scissor, node_inner);
    let (w_lo, w_hi) = (view.y.min.min(view.y.max), view.y.min.max(view.y.max));

    // Background + X gridlines behind the data layer. No Y gridlines: the
    // lane separators take that role.
    if let Some(bg) = spec.style.background {
        push_fill(
            out,
            format!("{id}.plot-bg"),
            data_rect,
            data_scissor,
            opaque(bg, opacity),
        );
    }
    if spec.style.grid {
        let grid_color = opaque(crate::tokens::BORDER, opacity * 0.7);
        for (i, t) in xs
            .ticks((view.x.min, view.x.max), 8)
            .into_iter()
            .enumerate()
        {
            let sx = view.project((t.value, view.y.min), xs, ys, data_rect).0;
            push_fill(
                out,
                format!("{id}.grid-x.{i}"),
                Rect::new(sx, data_rect.y, 1.0, data_rect.h),
                data_scissor,
                grid_color,
            );
        }
    }

    // This frame's lane geometry: bands + per-lane data domains over the
    // visible X window. Offscreen `Auto` lanes keep a placeholder domain
    // instead of scanning their samples (the virtualization contract).
    let lanes = resolve::resolve_lanes(spec, view.x, Some((w_lo, w_hi)));

    // Hairline separators at interior band boundaries (behind the data).
    let sep_color = opaque(crate::tokens::BORDER, opacity);
    for (i, r) in lanes.iter().enumerate().skip(1) {
        let bound = r.band.1; // this lane's top = previous lane's bottom
        if bound <= w_lo || bound >= w_hi {
            continue;
        }
        let sy = view.project((view.x.min, bound), xs, ys, data_rect).1;
        push_fill(
            out,
            format!("{id}.lane-sep.{i}"),
            Rect::new(data_rect.x, sy, data_rect.w, 1.0),
            data_scissor,
            sep_color,
        );
    }

    // The data layer: lanes wholly outside the stack window are skipped
    // before decimation and lowering. The palette index runs lane-major so
    // consecutive channels stay visually distinct.
    let bounds = resolve::data_bounds(spec);
    let origin = (axis_origin(bounds.x, xs), 0.0);
    let half_w = (((xs.forward(view.x.max) - xs.forward(view.x.min)) * 0.5).abs() as f32).max(1e-6);
    let half_h = (((view.y.max - view.y.min) * 0.5).abs() as f32).max(1e-6);
    let cx = (xs.map(view.x.min, origin.0) + xs.map(view.x.max, origin.0)) * 0.5;
    let cy = ((view.y.min + view.y.max) * 0.5) as f32;
    let camera = ResolvedCamera::orthographic(Vec2::new(cx, cy), half_w, half_h);

    let mut points: Vec<PointDraw> = Vec::new();
    let mut lines: Vec<LineDraw> = Vec::new();
    let mut mark_i = 0_usize;
    for (lane, r) in spec.lanes.iter().zip(&lanes) {
        let visible = r.band.1 > w_lo && r.band.0 < w_hi;
        for mark in &lane.marks {
            let i = mark_i;
            mark_i += 1;
            if !visible {
                continue;
            }
            match mark {
                Mark::Line(m) => {
                    let color = m
                        .color
                        .unwrap_or_else(|| crate::plot::palette::series_color(i));
                    let (samples, _) = m.series.snapshot();
                    let decimated;
                    let pts: &[crate::plot::Sample] = match spec.downsample {
                        Some(crate::plot::Decimation::MinMax) => {
                            let window = (view.x.min, view.x.max);
                            let budget = data_rect.w.max(1.0) as usize;
                            decimated = if m.curve.is_step() {
                                crate::plot::decimate::m4(&samples, window, budget)
                            } else {
                                crate::plot::decimate::minmax(&samples, window, budget)
                            };
                            &decimated
                        }
                        None => &samples,
                    };
                    let stepped;
                    let pts = if m.curve.is_step() {
                        stepped = step_points(pts, m.curve, xs);
                        &stepped
                    } else {
                        pts
                    };
                    // Normalize into the lane's band: after step expansion
                    // (the affine band map commutes with hold/riser logic),
                    // before lowering.
                    let normed: Vec<crate::plot::Sample> = pts
                        .iter()
                        .map(|&s| crate::plot::Sample::new(s.x, resolve::lane_norm_y(s.y, *r)))
                        .collect();
                    let lowered = lower_line(&normed, xs, ys, origin, color);
                    if !lowered.segments.segments.is_empty() {
                        lines.push(LineDraw {
                            geometry: crate::scene::LinesHandle::new(lowered.segments),
                            transform: Mat4::IDENTITY,
                            style: LineStyle {
                                width: m.width,
                                pattern: LinePattern::Solid,
                                size_mode: SizeMode::ScreenSpace,
                            },
                        });
                    }
                    if !lowered.joins.points.is_empty() {
                        points.push(PointDraw {
                            geometry: crate::scene::PointsHandle::new(lowered.joins),
                            transform: Mat4::IDENTITY,
                            style: PointStyle {
                                size: m.width,
                                shape: crate::scene::style::PointShape::Circle,
                                size_mode: SizeMode::ScreenSpace,
                            },
                            labels: None,
                            line_joins: true,
                        });
                    }
                }
                Mark::Scatter(m) => {
                    let color = m
                        .color
                        .unwrap_or_else(|| crate::plot::palette::series_color(i));
                    let (samples, _) = m.series.snapshot();
                    let normed: Vec<crate::plot::Sample> = samples
                        .iter()
                        .map(|&s| crate::plot::Sample::new(s.x, resolve::lane_norm_y(s.y, *r)))
                        .collect();
                    let pd = lower_scatter(&normed, xs, ys, origin, color);
                    if !pd.points.is_empty() {
                        points.push(PointDraw {
                            geometry: crate::scene::PointsHandle::new(pd),
                            transform: Mat4::IDENTITY,
                            style: PointStyle {
                                size: m.size,
                                shape: m.shape,
                                size_mode: SizeMode::ScreenSpace,
                            },
                            labels: None,
                            line_joins: false,
                        });
                    }
                }
            }
        }
    }

    let mut style = crate::scene::SceneStyle {
        show_axes: false,
        background: None,
        msaa_samples: spec.style.msaa_samples.clamp(1, 4),
        ..crate::scene::SceneStyle::default()
    };
    style.grid.planes = GridPlanes::NONE;
    let scene = std::sync::Arc::new(Scene3DData {
        meshes: Vec::new(),
        points,
        lines,
        camera,
        lights: crate::scene::LightRig::default(),
        style,
        capture_depth: false,
    });
    out.push(DrawOp::Scene3D {
        id: id.to_string().into(),
        rect: data_rect,
        scissor: data_scissor,
        scene,
        opacity: opacity.clamp(0.0, 1.0),
    });

    // X tick labels + title, as on a plain plot.
    let label_color = opaque(crate::tokens::MUTED_FOREGROUND, opacity);
    let size = 11.0;
    for (i, t) in xs
        .ticks((view.x.min, view.x.max), 8)
        .into_iter()
        .enumerate()
    {
        let sx = view.project((t.value, view.y.min), xs, ys, data_rect).0;
        if let Some(op) = centered_label(
            format!("{id}.xtick.{i}"),
            &t.label,
            sx,
            data_rect.y + data_rect.h + 4.0,
            label_scissor,
            label_color,
            size,
            HLabelAnchor::Center,
        ) {
            out.push(op);
        }
    }
    if let Some(title) = &spec.x.title
        && let Some(op) = centered_label(
            format!("{id}.xtitle"),
            title,
            data_rect.x + data_rect.w * 0.5,
            data_rect.y + data_rect.h + 16.0,
            label_scissor,
            opaque(crate::tokens::FOREGROUND, opacity),
            size,
            HLabelAnchor::Center,
        )
    {
        out.push(op);
    }

    // Lane labels, vertically centred per band in the left gutter — the Y
    // chrome *and* the legend. Ellipsized to the gutter, clipped to the
    // data rect's vertical span (a half-scrolled band's label never bleeds
    // into the top/bottom margins), skipped when the band is too short to
    // read.
    let gutter_w = (data_rect.x - node_inner.x).max(0.0);
    let gutter_scissor = intersect_scissor(
        own_scissor,
        Rect::new(node_inner.x, data_rect.y, gutter_w, data_rect.h),
    );
    let stack_span = (w_hi - w_lo).max(1e-9);
    for (li, (lane, r)) in spec.lanes.iter().zip(&lanes).enumerate() {
        let (b_lo, b_hi) = r.band;
        if b_hi <= w_lo || b_lo >= w_hi {
            continue;
        }
        let band_px = ((b_hi - b_lo) / stack_span) as f32 * data_rect.h;
        if band_px < 9.0 {
            continue; // an overview sliver — no room for a legible label
        }
        let mid = (b_lo + b_hi) * 0.5;
        let sy = view.project((view.x.min, mid), xs, ys, data_rect).1;
        let text = text_metrics::ellipsize_text(
            &lane.label,
            size,
            FontWeight::default(),
            false,
            (gutter_w - 10.0).max(1.0),
        );
        if let Some(op) = centered_label(
            format!("{id}.lane-label.{li}"),
            &text,
            data_rect.x - 6.0,
            sy,
            gutter_scissor,
            label_color,
            size,
            HLabelAnchor::Right,
        ) {
            out.push(op);
        }
    }

    // Active box-zoom selection band.
    if let Some(band) = ui_state.plot_zoom_band(id) {
        push_zoom_band(id, band, data_rect, data_scissor, opacity, out);
    }

    // Crosshair: vertical rule + the **hovered lane's** readout only —
    // never a row per lane.
    if spec.crosshair
        && let Some((px, py)) = ui_state.pointer_pos
        && data_rect.contains(px, py)
    {
        push_lane_crosshair(
            id,
            spec,
            &lanes,
            view,
            xs,
            data_rect,
            label_scissor,
            opacity,
            px,
            py,
            out,
        );
    }
}

/// Emit a lane plot's crosshair: the vertical rule spans the full data
/// rect, while the readout chip shows only the lane under the cursor (its
/// label + sample-and-hold value at the cursor x), with the dot riding
/// that lane's trace.
#[allow(clippy::too_many_arguments)]
fn push_lane_crosshair(
    id: &str,
    spec: &crate::plot::PlotSpec,
    lanes: &[crate::plot::resolve::ResolvedLane],
    view: crate::plot::PlotView,
    xs: crate::plot::Scale,
    data_rect: Rect,
    scissor: Option<Rect>,
    opacity: f32,
    cursor_px: f32,
    cursor_py: f32,
    out: &mut Vec<DrawOp>,
) {
    use crate::plot::resolve::lane_norm_y;
    let ys = crate::plot::Scale::linear();
    let (cursor_dx, cursor_sy) = view.unproject((cursor_px, cursor_py), xs, ys, data_rect);

    push_fill(
        out,
        format!("{id}.xhair"),
        Rect::new(cursor_px, data_rect.y, 1.0, data_rect.h),
        scissor,
        opaque(crate::tokens::MUTED_FOREGROUND, opacity * 0.6),
    );

    // The hovered lane: the band containing the cursor's stack coordinate.
    // Bands are half-open, but the topmost band closes its upper edge: a
    // top-anchored view unprojects the data rect's first pixel row to
    // exactly the stack total, and that row must still read as lane 0
    // rather than a dead strip.
    let Some(hovered) = lanes.iter().enumerate().position(|(i, r)| {
        r.band.0 <= cursor_sy && (cursor_sy < r.band.1 || (i == 0 && cursor_sy == r.band.1))
    }) else {
        return;
    };
    let lane = &spec.lanes[hovered];
    let r = lanes[hovered];
    // Palette indices run lane-major — recover the hovered lane's base.
    let base_i: usize = spec.lanes[..hovered].iter().map(|l| l.marks.len()).sum();

    let mut rows: Vec<CursorRow> = Vec::with_capacity(lane.marks.len());
    let mut dot_y_sum = 0.0_f32;
    let domain_span = (r.domain.1 - r.domain.0).abs();
    for (j, mark) in lane.marks.iter().enumerate() {
        let (samples, _) = mark.series().snapshot();
        let Some((sx, sy)) = series_value_at(&samples, cursor_dx, mark.curve(), xs) else {
            continue;
        };
        let color = mark.color_at(base_i + j);
        let (dpx, dpy) = view.project((sx, lane_norm_y(sy, r)), xs, ys, data_rect);
        dot_y_sum += dpy;
        let dot = 7.0;
        push_fill(
            out,
            format!("{id}.xhair-dot.{j}"),
            Rect::new(dpx - dot * 0.5, dpy - dot * 0.5, dot, dot),
            scissor,
            opaque(color, opacity),
        );
        // The row label is the lane's name (the mark label when explicitly
        // set — a multi-mark lane distinguishes its series).
        let explicit = match mark {
            crate::plot::Mark::Line(m) => m.label.clone(),
            crate::plot::Mark::Scatter(m) => m.label.clone(),
        };
        rows.push(CursorRow {
            color,
            label: explicit.unwrap_or_else(|| lane.label.clone()),
            value: ys.format(sy, domain_span),
        });
    }
    if rows.is_empty() {
        return;
    }
    let dots_mean_y = dot_y_sum / rows.len() as f32;
    push_cursor_chip(
        id,
        xs,
        cursor_dx,
        view,
        data_rect,
        scissor,
        opacity,
        cursor_px,
        cursor_py,
        dots_mean_y,
        rows,
        out,
    );
}

/// The sample governing a mark's value at a cursor data-x — what the
/// crosshair dot snaps to and the readout row shows. Linear lines and
/// scatters snap to the nearest sample; step curves are sample-and-hold, so
/// [`Curve::StepAfter`] reads the last sample at or before the cursor,
/// [`Curve::StepBefore`] the first at or after it, and [`Curve::StepMid`]
/// the nearest in **scale space** (the side of the visual midpoint the
/// cursor is on). `None` when no sample governs the cursor (e.g. before a
/// step-after trace begins).
fn series_value_at(
    samples: &[crate::plot::Sample],
    cursor_x: f64,
    curve: Option<crate::plot::Curve>,
    xs: crate::plot::Scale,
) -> Option<(f64, f64)> {
    use crate::plot::Curve;
    let fcursor = xs.forward(cursor_x);
    let mut best: Option<(f64, f64, f64)> = None; // (score, x, y): min score wins
    let score = |s: &crate::plot::Sample| -> Option<f64> {
        match curve {
            None | Some(Curve::Linear) => Some((s.x - cursor_x).abs()),
            Some(Curve::StepAfter) => (s.x <= cursor_x).then_some(cursor_x - s.x),
            Some(Curve::StepBefore) => (cursor_x <= s.x).then_some(s.x - cursor_x),
            Some(Curve::StepMid) => Some((xs.forward(s.x) - fcursor).abs()),
        }
    };
    for s in samples {
        if !s.x.is_finite() || !s.y.is_finite() {
            continue;
        }
        if let Some(d) = score(s)
            && best.is_none_or(|(bd, _, _)| d < bd)
        {
            best = Some((d, s.x, s.y));
        }
    }
    best.map(|(_, x, y)| (x, y))
}

/// One row of the multi-series cursor readout.
struct CursorRow {
    color: Color,
    label: String,
    value: String,
}

/// Emit the crosshair: a vertical rule following the cursor, a coloured dot at
/// each series' value nearest the cursor's data-x, and a stacked readout chip
/// (the time/x value as a header, then a `swatch · label · value` row per
/// series).
#[allow(clippy::too_many_arguments)]
fn push_plot_crosshair(
    id: &str,
    spec: &crate::plot::PlotSpec,
    view: crate::plot::PlotView,
    xs: crate::plot::Scale,
    ys: crate::plot::Scale,
    data_rect: Rect,
    scissor: Option<Rect>,
    opacity: f32,
    cursor_px: f32,
    cursor_py: f32,
    out: &mut Vec<DrawOp>,
) {
    let (cursor_dx, _) = view.unproject((cursor_px, data_rect.y), xs, ys, data_rect);

    // Vertical rule, following the cursor.
    push_fill(
        out,
        format!("{id}.xhair"),
        Rect::new(cursor_px, data_rect.y, 1.0, data_rect.h),
        scissor,
        opaque(crate::tokens::MUTED_FOREGROUND, opacity * 0.6),
    );

    // Per-series value at the cursor x: a coloured dot on the plot + a row.
    let yspan = (view.y.max - view.y.min).abs();
    let mut rows: Vec<CursorRow> = Vec::with_capacity(spec.marks.len());
    let mut dot_y_sum = 0.0_f32; // mean dot y → which side to steer the chip
    for (i, mark) in spec.marks.iter().enumerate() {
        let (samples, _) = mark.series().snapshot();
        let Some((sx, sy)) = series_value_at(&samples, cursor_dx, mark.curve(), xs) else {
            continue;
        };
        let color = mark.color_at(i);
        let (px, py) = view.project((sx, sy), xs, ys, data_rect);
        dot_y_sum += py;
        let dot = 7.0;
        push_fill(
            out,
            format!("{id}.xhair-dot.{i}"),
            Rect::new(px - dot * 0.5, py - dot * 0.5, dot, dot),
            scissor,
            opaque(color, opacity),
        );
        rows.push(CursorRow {
            color,
            label: mark.display_label(i),
            value: ys.format(sy, yspan),
        });
    }
    if rows.is_empty() {
        return;
    }
    let dots_mean_y = dot_y_sum / rows.len() as f32;

    push_cursor_chip(
        id,
        xs,
        cursor_dx,
        view,
        data_rect,
        scissor,
        opacity,
        cursor_px,
        cursor_py,
        dots_mean_y,
        rows,
        out,
    );
}

/// Lay out and emit the multi-series readout chip near the cursor.
#[allow(clippy::too_many_arguments)]
fn push_cursor_chip(
    id: &str,
    xs: crate::plot::Scale,
    cursor_dx: f64,
    view: crate::plot::PlotView,
    data_rect: Rect,
    scissor: Option<Rect>,
    opacity: f32,
    cursor_px: f32,
    cursor_py: f32,
    dots_mean_y: f32,
    rows: Vec<CursorRow>,
    out: &mut Vec<DrawOp>,
) {
    let size = 11.0;
    let lay = |t: &str| {
        text_metrics::layout_text(
            t,
            size,
            FontWeight::default(),
            false,
            TextWrap::NoWrap,
            None,
        )
    };
    // Numeric parts (the time header and the per-series values) measure *and*
    // render with tabular figures, so a changing value doesn't jitter.
    let lay_num = |t: &str| {
        text_metrics::layout_text_with_family(
            t,
            size,
            FontFamily::default(),
            FontWeight::default(),
            false,
            true, // tabular
            TextWrap::NoWrap,
            None,
        )
    };
    let swatch = 8.0;
    let sw_gap = 6.0; // swatch → label
    let col_gap = 16.0; // label → value
    let pad = 7.0;
    let row_h = 16.0;
    let head_gap = 4.0; // header → first row

    // Header: the time / x value under the cursor.
    let xspan = (view.x.max - view.x.min).abs();
    let header = xs.format(cursor_dx, xspan);
    let head_layout = lay_num(&header);
    let head_w = head_layout.width.max(1.0);
    let head_h = head_layout.height.max(head_layout.line_height);

    // Measure rows, tracking the widest content so values right-align.
    let measured: Vec<(
        CursorRow,
        text_metrics::TextLayout,
        f32,
        text_metrics::TextLayout,
        f32,
    )> = rows
        .into_iter()
        .map(|r| {
            let ll = lay(&r.label);
            let lw = ll.width.max(1.0);
            let vl = lay_num(&r.value);
            let vw = vl.width.max(1.0);
            (r, ll, lw, vl, vw)
        })
        .collect();
    let rows_content_w = measured
        .iter()
        .map(|(_, _, lw, _, vw)| swatch + sw_gap + lw + col_gap + vw)
        .fold(0.0_f32, f32::max);
    let content_w = rows_content_w.max(head_w);
    let chip_w = content_w + 2.0 * pad;
    let chip_h = pad + head_h + head_gap + measured.len() as f32 * row_h + pad;

    // Float the chip diagonally off the cursor so it sits near where the user
    // is looking without covering the cursor point itself.
    let off = 14.0;
    let right = data_rect.x + data_rect.w;
    let bottom = data_rect.y + data_rect.h;

    // Horizontal: prefer the cursor's right; flip left near the right edge.
    let mut cx = cursor_px + off;
    if cx + chip_w > right - 4.0 {
        cx = cursor_px - off - chip_w;
    }
    cx = cx.clamp(
        data_rect.x + 2.0,
        (right - chip_w - 2.0).max(data_rect.x + 2.0),
    );

    // Vertical: steer to the side *opposite* the series-dot cluster (the trace
    // near the cursor), so the readout doesn't sit on the data. Fall back to
    // whichever side actually fits, then to the roomier side.
    let top_room = cursor_py - data_rect.y;
    let bot_room = bottom - cursor_py;
    let fits_above = top_room >= chip_h + off;
    let fits_below = bot_room >= chip_h + off;
    let prefer_above = dots_mean_y >= cursor_py; // dots below cursor → go above
    let place_above = if prefer_above {
        fits_above || (!fits_below && top_room >= bot_room)
    } else {
        !fits_below && (fits_above || top_room >= bot_room)
    };
    let mut cy = if place_above {
        cursor_py - off - chip_h
    } else {
        cursor_py + off
    };
    cy = cy.clamp(
        data_rect.y + 2.0,
        (bottom - chip_h - 2.0).max(data_rect.y + 2.0),
    );
    let chip = Rect::new(cx, cy, chip_w, chip_h);

    let mut uniforms = UniformBlock::new();
    uniforms.insert(
        "fill",
        UniformValue::Color(opaque(crate::tokens::POPOVER, opacity)),
    );
    uniforms.insert(
        "stroke",
        UniformValue::Color(opaque(crate::tokens::BORDER, opacity)),
    );
    uniforms.insert("stroke_width", UniformValue::F32(1.0));
    uniforms.insert("radius", UniformValue::F32(5.0));
    uniforms.insert("inner_rect", inner_rect_uniform(chip));
    out.push(DrawOp::Quad {
        id: format!("{id}.xhair-chip").into(),
        rect: chip,
        scissor,
        shader: ShaderHandle::Stock(StockShader::RoundedRect),
        uniforms,
    });

    // Header row (muted, tabular).
    out.push(glyph_run(
        format!("{id}.xhair-head"),
        Rect::new(cx + pad, cy + pad, head_w, head_h),
        scissor,
        opaque(crate::tokens::MUTED_FOREGROUND, opacity),
        &header,
        size,
        head_layout,
        true,
    ));

    // Series rows: swatch, label (left), value (right-aligned).
    let rows_top = cy + pad + head_h + head_gap;
    for (j, (r, ll, lw, vl, vw)) in measured.into_iter().enumerate() {
        let row_y = rows_top + j as f32 * row_h;
        let mid = row_y + row_h * 0.5;
        push_fill(
            out,
            format!("{id}.xhair-sw.{j}"),
            Rect::new(cx + pad, mid - swatch * 0.5, swatch, swatch),
            scissor,
            opaque(r.color, opacity),
        );
        let lh = ll.height.max(ll.line_height);
        out.push(label_glyph(
            format!("{id}.xhair-lb.{j}"),
            Rect::new(cx + pad + swatch + sw_gap, mid - lh * 0.5, lw, lh),
            scissor,
            opaque(crate::tokens::POPOVER_FOREGROUND, opacity),
            &r.label,
            size,
            ll,
        ));
        let vh = vl.height.max(vl.line_height);
        out.push(glyph_run(
            format!("{id}.xhair-val.{j}"),
            Rect::new(cx + chip_w - pad - vw, mid - vh * 0.5, vw, vh),
            scissor,
            opaque(crate::tokens::POPOVER_FOREGROUND, opacity),
            &r.value,
            size,
            vl,
            true,
        ));
    }
}

/// Emit the legend — a swatch + series label per mark, stacked in the
/// configured corner of the data rect. No-op when `spec.legend` is `None`.
fn push_legend(
    spec: &crate::plot::PlotSpec,
    id: &str,
    data_rect: Rect,
    scissor: Option<Rect>,
    opacity: f32,
    out: &mut Vec<DrawOp>,
) {
    use crate::plot::LegendPosition;
    let Some(pos) = spec.legend else {
        return;
    };
    if spec.marks.is_empty() {
        return;
    }

    let size = 11.0;
    let swatch = 9.0;
    let sw_gap = 6.0;
    let pad = 7.0;
    let row_h = 18.0;

    // Measure entries (resolved colour + display label per mark).
    struct Entry {
        color: Color,
        label: String,
        layout: text_metrics::TextLayout,
        w: f32,
    }
    let mut entries: Vec<Entry> = Vec::with_capacity(spec.marks.len());
    let mut max_label_w = 0.0_f32;
    for (i, mark) in spec.marks.iter().enumerate() {
        let label = mark.display_label(i);
        let layout = text_metrics::layout_text(
            &label,
            size,
            FontWeight::default(),
            false,
            TextWrap::NoWrap,
            None,
        );
        let w = layout.width.max(1.0);
        max_label_w = max_label_w.max(w);
        entries.push(Entry {
            color: mark.color_at(i),
            label,
            layout,
            w,
        });
    }

    let chip_w = swatch + sw_gap + max_label_w + 2.0 * pad;
    let chip_h = entries.len() as f32 * row_h + 2.0 * pad;
    let margin = 8.0;
    let right = data_rect.x + data_rect.w;
    let bottom = data_rect.y + data_rect.h;
    let (cx, cy) = match pos {
        LegendPosition::TopRight => (right - margin - chip_w, data_rect.y + margin),
        LegendPosition::TopLeft => (data_rect.x + margin, data_rect.y + margin),
        LegendPosition::BottomRight => (right - margin - chip_w, bottom - margin - chip_h),
        LegendPosition::BottomLeft => (data_rect.x + margin, bottom - margin - chip_h),
    };
    let chip = Rect::new(cx, cy, chip_w, chip_h);

    let mut uniforms = UniformBlock::new();
    uniforms.insert(
        "fill",
        UniformValue::Color(opaque(crate::tokens::POPOVER, opacity * 0.92)),
    );
    uniforms.insert(
        "stroke",
        UniformValue::Color(opaque(crate::tokens::BORDER, opacity)),
    );
    uniforms.insert("stroke_width", UniformValue::F32(1.0));
    uniforms.insert("radius", UniformValue::F32(5.0));
    uniforms.insert("inner_rect", inner_rect_uniform(chip));
    out.push(DrawOp::Quad {
        id: format!("{id}.legend").into(),
        rect: chip,
        scissor,
        shader: ShaderHandle::Stock(StockShader::RoundedRect),
        uniforms,
    });

    for (j, e) in entries.into_iter().enumerate() {
        let mid = cy + pad + j as f32 * row_h + row_h * 0.5;
        push_fill(
            out,
            format!("{id}.legend-sw.{j}"),
            Rect::new(cx + pad, mid - swatch * 0.5, swatch, swatch),
            scissor,
            opaque(e.color, opacity),
        );
        let h = e.layout.height.max(e.layout.line_height);
        out.push(label_glyph(
            format!("{id}.legend-lb.{j}"),
            Rect::new(cx + pad + swatch + sw_gap, mid - h * 0.5, e.w, h),
            scissor,
            opaque(crate::tokens::POPOVER_FOREGROUND, opacity),
            &e.label,
            size,
            e.layout,
        ));
    }
}

/// Horizontal placement of a plot label relative to its anchor x.
enum HLabelAnchor {
    /// Centre the text box on the anchor x.
    Center,
    /// Place the text box's right edge at the anchor x.
    Right,
    /// Place the text box's left edge at the anchor x.
    Left,
}

/// Build a measured tick / title [`DrawOp::GlyphRun`] anchored at
/// `(anchor_x, mid_y)` with the given horizontal placement, vertically
/// centred on `mid_y`. `None` for empty text.
#[allow(clippy::too_many_arguments)]
fn centered_label(
    id: String,
    text: &str,
    anchor_x: f32,
    mid_y: f32,
    scissor: Option<Rect>,
    color: Color,
    size: f32,
    anchor: HLabelAnchor,
) -> Option<DrawOp> {
    if text.is_empty() {
        return None;
    }
    let layout = text_metrics::layout_text(
        text,
        size,
        FontWeight::default(),
        false,
        TextWrap::NoWrap,
        None,
    );
    let w = layout.width.max(1.0);
    let h = layout.height.max(layout.line_height);
    let x = match anchor {
        HLabelAnchor::Center => anchor_x - w * 0.5,
        HLabelAnchor::Right => anchor_x - w,
        HLabelAnchor::Left => anchor_x,
    };
    Some(label_glyph(
        id,
        Rect::new(x, mid_y - h * 0.5, w, h),
        scissor,
        color,
        text,
        size,
        layout,
    ))
}

/// Emit axis tick + title labels for a scene, projecting each world-space
/// label through the resolved camera. Backend-neutral: pushes only text.
#[allow(clippy::too_many_arguments)]
fn push_axis_labels(
    axes: &crate::scene::Axes,
    grid: &crate::scene::style::GridSettings,
    camera: &crate::scene::ResolvedCamera,
    scene_rect: Rect,
    scissor: Option<Rect>,
    scene_id: &str,
    opacity: f32,
    occluder: Option<&crate::scene::SceneDepthMap>,
    out: &mut Vec<DrawOp>,
) {
    let color = opaque(axes.label_color, opacity);
    for (i, label) in axes.labels(grid).into_iter().enumerate() {
        if let Some(op) = scene_label(
            camera,
            scene_rect,
            scissor,
            label.world,
            &label.text,
            color,
            axes.label_size,
            format!("{scene_id}.axis-label.{i}"),
            crate::scene::LabelPlacement::Center,
            0.0,
            occluder,
        ) {
            out.push(op);
        }
    }
}

/// Marker radius in logical px, for label gap + hover-pick threshold.
/// World-sized markers project to a varying screen size, so fall back to a
/// reasonable constant rather than guessing.
fn marker_radius_px(style: &crate::scene::PointStyle) -> f32 {
    match style.size_mode {
        crate::scene::SizeMode::ScreenSpace => (style.size * 0.5).max(2.0),
        crate::scene::SizeMode::World => 8.0,
    }
}

/// Emit a scatter mark's per-point labels: persistent text for
/// [`LabelDisplay::Always`], or a single hover chip for
/// [`LabelDisplay::Hover`]. Reuses the depth map for occlusion (persistent
/// labels) / hover pickability.
/// Emit a mark's point labels. For [`LabelDisplay::Hover`], also returns the
/// picked point as `(cursor_distance², point_index)` so the caller can surface
/// it to the app; `None` when nothing is hovered or the mark isn't hover-typed.
#[allow(clippy::too_many_arguments)]
fn push_point_labels(
    draw: &crate::scene::PointDraw,
    camera: &crate::scene::ResolvedCamera,
    scene_rect: Rect,
    scissor: Option<Rect>,
    scene_id: &str,
    mark_index: usize,
    opacity: f32,
    occluder: Option<&crate::scene::SceneDepthMap>,
    pointer: Option<(f32, f32)>,
    out: &mut Vec<DrawOp>,
) -> Option<(f32, usize)> {
    let Some(labels) = &draw.labels else {
        return None;
    };
    let (data, _) = draw.geometry.snapshot();
    let marker_r = marker_radius_px(&draw.style);

    match labels.display {
        crate::scene::LabelDisplay::Always => {
            let color = opaque(labels.color.unwrap_or(tokens::FOREGROUND), opacity);
            for (i, point) in data.points.iter().enumerate() {
                let Some(text) = labels.get(i) else { continue };
                let world = draw.transform.transform_point3(point.position);
                if let Some(op) = scene_label(
                    camera,
                    scene_rect,
                    scissor,
                    world,
                    text,
                    color,
                    labels.size,
                    format!("{scene_id}.point-label.{mark_index}.{i}"),
                    labels.placement,
                    marker_r + 4.0,
                    occluder,
                ) {
                    out.push(op);
                }
            }
            None
        }
        crate::scene::LabelDisplay::Hover => {
            let (px, py) = pointer?;
            // Pick the labelled point nearest the cursor within the marker's
            // reach. Skip points the depth map says are hidden — you can't
            // hover what you can't see — but allow hover before a map exists.
            let threshold = marker_r + 6.0;
            let mut best: Option<(f32, usize, crate::scene::glam::Vec3)> = None;
            for (i, point) in data.points.iter().enumerate() {
                if labels.get(i).is_none() {
                    continue;
                }
                let world = draw.transform.transform_point3(point.position);
                if occluder.is_some_and(|m| m.occludes(world)) {
                    continue;
                }
                let Some(scr) = camera.project_to_screen(world, scene_rect) else {
                    continue;
                };
                let d2 = (scr.x - px).powi(2) + (scr.y - py).powi(2);
                if d2 <= threshold * threshold && best.is_none_or(|(bd, _, _)| d2 < bd) {
                    best = Some((d2, i, world));
                }
            }
            let (d2, i, world) = best?;
            let text = labels.get(i)?;
            push_tooltip_chip(
                camera,
                scene_rect,
                scissor,
                world,
                text,
                labels.size,
                format!("{scene_id}.point-tooltip.{mark_index}"),
                labels.placement,
                marker_r + 8.0,
                opacity,
                out,
            );
            // Surface the pick (distance² + point index) to the caller; the
            // chip is drawn either way.
            Some((d2, i))
        }
    }
}

/// Draw a hover tooltip: a rounded popover chip (fill + border) behind the
/// label text, anchored off the point. The caller has already confirmed the
/// point is visible, so no occlusion gate here.
#[allow(clippy::too_many_arguments)]
fn push_tooltip_chip(
    camera: &crate::scene::ResolvedCamera,
    scene_rect: Rect,
    scissor: Option<Rect>,
    world: crate::scene::glam::Vec3,
    text: &str,
    size: f32,
    id: String,
    placement: crate::scene::LabelPlacement,
    gap: f32,
    opacity: f32,
    out: &mut Vec<DrawOp>,
) {
    let Some((text_rect, layout)) =
        project_label(camera, scene_rect, world, text, size, placement, gap)
    else {
        return;
    };
    let (pad_x, pad_y) = (6.0, 3.0);
    let chip = Rect::new(
        text_rect.x - pad_x,
        text_rect.y - pad_y,
        text_rect.w + 2.0 * pad_x,
        text_rect.h + 2.0 * pad_y,
    );
    let mut uniforms = UniformBlock::new();
    uniforms.insert(
        "fill",
        UniformValue::Color(opaque(tokens::POPOVER, opacity)),
    );
    uniforms.insert(
        "stroke",
        UniformValue::Color(opaque(tokens::BORDER, opacity)),
    );
    uniforms.insert("stroke_width", UniformValue::F32(1.0));
    uniforms.insert("radius", UniformValue::F32(5.0));
    uniforms.insert("inner_rect", inner_rect_uniform(chip));
    out.push(DrawOp::Quad {
        id: format!("{id}.chip").into(),
        rect: chip,
        scissor,
        shader: ShaderHandle::Stock(StockShader::RoundedRect),
        uniforms,
    });
    out.push(label_glyph(
        format!("{id}.text"),
        text_rect,
        scissor,
        opaque(tokens::POPOVER_FOREGROUND, opacity),
        text,
        size,
        layout,
    ));
}

/// Resolve the effective `(fill, stroke, text_color, font_weight)`
/// for paint.
///
/// Hover and press are applied as **envelope mixes**: the eased amounts
/// `hover` / `press` (both 0..1, written by the animation tracker into
/// [`UiState::envelope`]) lerp the build-time colour toward its
/// state-modulated form. This composition keeps state easing
/// independent of mid-flight changes to `n.fill` — the author can swap
/// a button's colour during a hover and the new colour appears with
/// the same eased lighten amount, no fighting between trackers.
///
/// Surfaces with no resting fill (`.ghost()`, `.outline()`, inactive tab
/// triggers) get a **synthesized state-only fill** instead — a faint
/// `ACCENT` whose alpha rises with hover and press. Mirrors the
/// shadcn idiom `hover:bg-accent active:bg-accent/80`: transparent at
/// rest, a soft surface fades in on interaction. Without this, the
/// envelope mix above has nothing to land on (`None.map(...)` is
/// `None`) and ghost surfaces show no feedback at all.
///
/// The synthesis only fires when the node already declares some
/// surface affordance — a non-zero radius or an explicit stroke. That
/// excludes layout-only focusable containers (the `stack(...)` outers
/// of `slider`, `switch`, `resize_handle`) where a translucent
/// rectangle behind the actual visual would compete with the widget's
/// own thumb / track / hairline.
///
/// Disabled and loading have no paint-time delta: the runtime's
/// state map only ever holds Focus / Hover / Press
/// (`UiState::apply_to_state`), and `.disabled()` / `.loading()` set
/// their colours and opacity on the `El` when it is built.
fn apply_state(
    n: &El,
    hover: f32,
    press: f32,
    palette: &Palette,
) -> (Option<Color>, Option<Color>, Option<Color>, FontWeight) {
    // Resolve token rgb against the active palette *before* applying
    // any rgb-modifying op. lighten/darken/mix bake the result and
    // strip the token, so we have to compose the op against the
    // palette's rgb here — otherwise hover/press visuals are computed
    // off the compile-time dark fallback regardless of theme.
    let mut fill = n.fill.map(|c| palette.resolve(c));
    let stroke = n.stroke.map(|c| palette.resolve(c));
    let mut text_color = n.text_color.map(|c| palette.resolve(c));
    let weight = n.font_weight;

    // Filled surfaces: hover/press mix the fill toward the page
    // background — the general form of shadcn's `hover:bg-primary/90`
    // / `hover:bg-secondary/80` alpha hovers, direction-correct in
    // both themes (see `tokens::HOVER_MIX_TOWARD_BG`): a near-white
    // primary button on a dark page darkens, the same button on a
    // light page lightens. Borders and label colors stay put, as in
    // shadcn.
    if fill.is_some() && (hover > 0.0 || press > 0.0) {
        let bg = palette.resolve(tokens::BACKGROUND);
        let toward = (tokens::HOVER_MIX_TOWARD_BG * hover + tokens::PRESS_MIX_TOWARD_BG * press)
            .clamp(0.0, 1.0);
        fill = fill.map(|c| {
            // Preserve the fill's own alpha (tinted badges): only rgb
            // walks toward the background.
            let a = c.a;
            c.mix(bg, toward).with_alpha(a)
        });
    }
    // A node whose fill comes from its surface role (an input's
    // trough, a selected row) authors none, but it is not unfilled:
    // synthesising a hover fill here would *replace* the role's — the
    // trough fading out to transparent and back in as accent on every
    // pointer entry.
    let unfilled = n.fill.is_none() && !n.surface_role.provides_fill();
    if unfilled && (hover > 0.0 || press > 0.0) {
        if n.metrics_role == Some(crate::metrics::MetricsRole::TableRow) {
            // shadcn table rows: `hover:bg-muted/50`.
            let alpha = 0.5 * hover.max(press);
            fill = Some(tokens::MUTED.with_alpha(alpha));
        } else if n.radius.any_nonzero() || n.stroke.is_some() {
            // Ghost / outline / menu rows: the full shadcn
            // `hover:bg-accent hover:text-accent-foreground` — a real
            // accent surface fades in (not a faint wash) and the
            // label walks to the accent foreground with it.
            // ACCENT.with_alpha keeps the token name, so the final
            // resolve_palette walk swaps the rgb to the active
            // palette.
            let amount = hover.max(press);
            fill = Some(tokens::ACCENT.with_alpha(amount));
            text_color =
                text_color.map(|c| c.mix(palette.resolve(tokens::ACCENT_FOREGROUND), amount));
        }
    }

    (fill, stroke, text_color, weight)
}

/// Pack a rect as the `inner_rect` uniform value (vec4 of x, y, w, h).
fn inner_rect_uniform(r: Rect) -> UniformValue {
    UniformValue::Vec4([r.x, r.y, r.w, r.h])
}

fn intersect_scissor(current: Option<Rect>, next: Rect) -> Option<Rect> {
    match current {
        Some(r) => Some(r.intersect(next).unwrap_or(Rect::new(0.0, 0.0, 0.0, 0.0))),
        None => Some(next),
    }
}

fn rect_visible_in_scissor(rect: Rect, scissor: Option<Rect>) -> bool {
    if rect.w <= 0.0 || rect.h <= 0.0 {
        return false;
    }
    match scissor {
        Some(clip) => rect.intersect(clip).is_some(),
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::UiState;
    use crate::{button, column, row, text};

    fn test_camera(eye: crate::scene::glam::Vec3) -> crate::scene::ResolvedCamera {
        crate::scene::ResolvedCamera {
            eye,
            target: crate::scene::glam::Vec3::ZERO,
            up: crate::scene::glam::Vec3::Y,
            projection: crate::scene::Projection::Perspective {
                fov_y: std::f32::consts::FRAC_PI_4,
            },
            near: 0.1,
            far: 200.0,
        }
    }

    /// A 1×1 all-far depth map for `cam`/`rect` — occludes nothing in view,
    /// so labels project normally (isolates projection from occlusion).
    fn unoccluded(cam: crate::scene::ResolvedCamera, rect: Rect) -> crate::scene::SceneDepthMap {
        crate::scene::SceneDepthMap {
            camera: cam,
            rect,
            width: 1,
            height: 1,
            depth: std::sync::Arc::from(vec![1.0_f32]),
        }
    }

    #[test]
    fn scene_label_projects_in_front_and_culls_behind() {
        use crate::scene::glam::Vec3;
        let cam = test_camera(Vec3::new(0.0, 0.0, 5.0));
        let rect = Rect::new(0.0, 0.0, 200.0, 200.0);
        let map = unoccluded(cam, rect);
        // The origin is dead ahead → a label centred near the rect centre.
        let op = scene_label(
            &cam,
            rect,
            None,
            Vec3::ZERO,
            "0",
            Color::srgb_u8(255, 255, 255),
            11.0,
            "t.l.0".into(),
            crate::scene::LabelPlacement::Center,
            0.0,
            Some(&map),
        );
        let Some(DrawOp::GlyphRun {
            rect: r,
            anchor,
            text,
            ..
        }) = op
        else {
            panic!("expected a GlyphRun for an in-front point");
        };
        assert_eq!(text, "0");
        assert_eq!(anchor, TextAnchor::Middle);
        assert!((r.x + r.w * 0.5 - 100.0).abs() < 5.0, "centred in x");
        assert!((r.y + r.h * 0.5 - 100.0).abs() < 5.0, "centred in y");

        // A point behind the eye produces nothing.
        let behind = scene_label(
            &cam,
            rect,
            None,
            Vec3::new(0.0, 0.0, 20.0),
            "x",
            Color::srgb_u8(255, 255, 255),
            11.0,
            "t.l.1".into(),
            crate::scene::LabelPlacement::Center,
            0.0,
            Some(&map),
        );
        assert!(behind.is_none(), "points behind the camera are culled");

        // A point far off-axis but in front projects outside the rect.
        let off = scene_label(
            &cam,
            rect,
            None,
            Vec3::new(100.0, 0.0, 0.0),
            "x",
            Color::srgb_u8(255, 255, 255),
            11.0,
            "t.l.2".into(),
            crate::scene::LabelPlacement::Center,
            0.0,
            Some(&map),
        );
        assert!(off.is_none(), "off-rect labels are culled");
    }

    #[test]
    fn hover_pick_returns_nearest_labelled_point() {
        use crate::scene::glam::{Mat4, Vec3};
        use crate::scene::{
            PointData, PointDraw, PointLabels, PointStyle, PointsHandle, ScenePoint,
        };

        let cam = test_camera(Vec3::new(0.0, 0.0, 5.0));
        let rect = Rect::new(0.0, 0.0, 200.0, 200.0);
        let map = unoccluded(cam, rect);

        // Point 0 at the origin (projects to the rect centre); point 1 off to
        // the side. Both carry hover labels.
        let draw = PointDraw {
            line_joins: false,
            geometry: PointsHandle::new(PointData {
                points: vec![
                    ScenePoint {
                        position: Vec3::ZERO,
                        color: [1.0; 4],
                    },
                    ScenePoint {
                        position: Vec3::new(2.0, 0.0, 0.0),
                        color: [1.0; 4],
                    },
                ],
            }),
            transform: Mat4::IDENTITY,
            style: PointStyle::default(),
            labels: Some(PointLabels::new(["A", "B"]).on_hover()),
        };
        let pick = |cursor| {
            let mut out = Vec::new();
            push_point_labels(
                &draw,
                &cam,
                rect,
                None,
                "scene",
                0,
                1.0,
                Some(&map),
                cursor,
                &mut out,
            )
        };

        // Cursor at the rect centre → picks the centred point (index 0).
        assert_eq!(
            pick(Some((100.0, 100.0))).map(|(_, i)| i),
            Some(0),
            "cursor over the centred point picks index 0"
        );
        // Cursor far from every point → no pick.
        assert!(
            pick(Some((10.0, 10.0))).is_none(),
            "cursor off every point picks nothing"
        );
        // No pointer at all → no pick.
        assert!(pick(None).is_none());
    }

    #[test]
    fn consider_pick_keeps_the_nearest() {
        use crate::scene::ScenePointPick;
        let p = |point| ScenePointPick {
            scene: "s".into(),
            mark: 0,
            point,
        };
        let mut s = DrawOpsStats::default();
        assert!(s.hovered_scene_point.is_none());
        s.consider_pick(100.0, p(7));
        assert_eq!(s.hovered_scene_point.as_ref().unwrap().point, 7);
        s.consider_pick(25.0, p(3)); // nearer wins
        assert_eq!(s.hovered_scene_point.as_ref().unwrap().point, 3);
        s.consider_pick(80.0, p(9)); // farther does not replace
        assert_eq!(s.hovered_scene_point.as_ref().unwrap().point, 3);
    }

    #[test]
    fn scene_label_occludes_without_map_and_behind_geometry() {
        use crate::scene::glam::Vec3;
        let cam = test_camera(Vec3::new(0.0, 0.0, 5.0));
        let rect = Rect::new(0.0, 0.0, 200.0, 200.0);
        let args = |occ: Option<&crate::scene::SceneDepthMap>| {
            scene_label(
                &cam,
                rect,
                None,
                Vec3::ZERO,
                "0",
                Color::srgb_u8(255, 255, 255),
                11.0,
                "t.l".into(),
                crate::scene::LabelPlacement::Center,
                0.0,
                occ,
            )
        };
        // No depth map yet → the fail-safe hides every label.
        assert!(args(None).is_none(), "no map hides labels");
        // A near surface in front of the anchor hides it.
        let near = crate::scene::SceneDepthMap {
            width: 1,
            height: 1,
            depth: std::sync::Arc::from(vec![0.0_f32]),
            ..unoccluded(cam, rect)
        };
        assert!(args(Some(&near)).is_none(), "occluded anchor is hidden");
        // An all-far map (empty background) lets it through.
        assert!(
            args(Some(&unoccluded(cam, rect))).is_some(),
            "visible anchor draws"
        );
    }

    #[test]
    fn push_axis_labels_emits_only_projected_text() {
        use crate::scene::Axes;
        use crate::scene::glam::Vec3;
        use crate::scene::style::GridSettings;
        let cam = test_camera(Vec3::new(15.0, 15.0, 15.0));
        let rect = Rect::new(0.0, 0.0, 400.0, 400.0);
        let map = unoccluded(cam, rect);
        let mut out = Vec::new();
        push_axis_labels(
            &Axes::titles("X", "Y", "Z"),
            &GridSettings::default(),
            &cam,
            rect,
            None,
            "scene",
            1.0,
            Some(&map),
            &mut out,
        );
        assert!(out.len() > 5, "default grid yields many ticks in view");
        for op in &out {
            match op {
                DrawOp::GlyphRun { id, .. } => {
                    assert!(id.starts_with("scene.axis-label."), "stable label id");
                }
                other => panic!("axis labels must be text, got {other:?}"),
            }
        }

        // With no depth map, the fail-safe suppresses all labels.
        let mut none_out = Vec::new();
        push_axis_labels(
            &Axes::titles("X", "Y", "Z"),
            &GridSettings::default(),
            &cam,
            rect,
            None,
            "scene",
            1.0,
            None,
            &mut none_out,
        );
        assert!(none_out.is_empty(), "no map → no labels");
    }

    /// One-point scatter mark labelled "A" at the origin, plus a camera/rect
    /// where the origin projects to the rect centre (100, 100).
    fn labeled_point(display: crate::scene::LabelDisplay) -> crate::scene::PointDraw {
        use crate::scene::glam::{Mat4, Vec3};
        use crate::scene::{PointData, PointLabels, PointStyle, PointsHandle, ScenePoint};
        let geometry = PointsHandle::new(PointData {
            points: vec![ScenePoint {
                position: Vec3::ZERO,
                color: [1.0; 4],
            }],
        });
        let labels = PointLabels::new(["A"]);
        let labels = match display {
            crate::scene::LabelDisplay::Always => labels.always(),
            crate::scene::LabelDisplay::Hover => labels.on_hover(),
        };
        crate::scene::PointDraw {
            geometry,
            transform: Mat4::IDENTITY,
            style: PointStyle::default(),
            labels: Some(labels),
            line_joins: false,
        }
    }

    #[test]
    fn always_point_labels_emit_offset_glyphs() {
        use crate::scene::glam::Vec3;
        let cam = test_camera(Vec3::new(0.0, 0.0, 5.0));
        let rect = Rect::new(0.0, 0.0, 200.0, 200.0);
        let map = unoccluded(cam, rect);
        let draw = labeled_point(crate::scene::LabelDisplay::Always);
        let mut out = Vec::new();
        push_point_labels(
            &draw,
            &cam,
            rect,
            None,
            "scene",
            0,
            1.0,
            Some(&map),
            None,
            &mut out,
        );
        let glyph = out.iter().find_map(|op| match op {
            DrawOp::GlyphRun { text, rect, .. } if text == "A" => Some(*rect),
            _ => None,
        });
        let r = glyph.expect("labelled point emits a GlyphRun");
        // Default placement is Above: the box sits above the point (which
        // projects to the rect centre, y≈100), and is centred in x.
        assert!((r.x + r.w * 0.5 - 100.0).abs() < 5.0, "centred in x");
        assert!(r.y + r.h < 100.0, "label sits above the point");
    }

    #[test]
    fn always_point_labels_hide_when_occluded() {
        use crate::scene::glam::Vec3;
        let cam = test_camera(Vec3::new(0.0, 0.0, 5.0));
        let rect = Rect::new(0.0, 0.0, 200.0, 200.0);
        // A surface right at the front occludes the origin point.
        let near = crate::scene::SceneDepthMap {
            width: 1,
            height: 1,
            depth: std::sync::Arc::from(vec![0.0_f32]),
            ..unoccluded(cam, rect)
        };
        let draw = labeled_point(crate::scene::LabelDisplay::Always);
        let mut out = Vec::new();
        push_point_labels(
            &draw,
            &cam,
            rect,
            None,
            "scene",
            0,
            1.0,
            Some(&near),
            None,
            &mut out,
        );
        assert!(out.is_empty(), "occluded point label is hidden");
    }

    #[test]
    fn hover_tooltip_picks_point_under_cursor_and_draws_a_chip() {
        use crate::scene::glam::Vec3;
        let cam = test_camera(Vec3::new(0.0, 0.0, 5.0));
        let rect = Rect::new(0.0, 0.0, 200.0, 200.0);
        let map = unoccluded(cam, rect);
        let draw = labeled_point(crate::scene::LabelDisplay::Hover);

        // Cursor on the point (which projects to centre) → chip + text.
        let mut hit = Vec::new();
        push_point_labels(
            &draw,
            &cam,
            rect,
            None,
            "scene",
            0,
            1.0,
            Some(&map),
            Some((100.0, 100.0)),
            &mut hit,
        );
        assert!(
            hit.iter().any(|op| matches!(op, DrawOp::Quad { .. })),
            "tooltip draws a chip background"
        );
        assert!(
            hit.iter()
                .any(|op| matches!(op, DrawOp::GlyphRun { text, .. } if text == "A")),
            "tooltip draws the label text"
        );

        // Cursor far from any point → nothing.
        let mut miss = Vec::new();
        push_point_labels(
            &draw,
            &cam,
            rect,
            None,
            "scene",
            0,
            1.0,
            Some(&map),
            Some((10.0, 10.0)),
            &mut miss,
        );
        assert!(miss.is_empty(), "no point near the cursor → no tooltip");

        // No pointer at all → nothing.
        let mut none = Vec::new();
        push_point_labels(
            &draw,
            &cam,
            rect,
            None,
            "scene",
            0,
            1.0,
            Some(&map),
            None,
            &mut none,
        );
        assert!(none.is_empty(), "no cursor → no tooltip");
    }

    #[test]
    fn hover_tooltip_skips_occluded_points() {
        use crate::scene::glam::Vec3;
        let cam = test_camera(Vec3::new(0.0, 0.0, 5.0));
        let rect = Rect::new(0.0, 0.0, 200.0, 200.0);
        let near = crate::scene::SceneDepthMap {
            width: 1,
            height: 1,
            depth: std::sync::Arc::from(vec![0.0_f32]),
            ..unoccluded(cam, rect)
        };
        let draw = labeled_point(crate::scene::LabelDisplay::Hover);
        let mut out = Vec::new();
        push_point_labels(
            &draw,
            &cam,
            rect,
            None,
            "scene",
            0,
            1.0,
            Some(&near),
            Some((100.0, 100.0)),
            &mut out,
        );
        assert!(out.is_empty(), "can't hover a point hidden behind geometry");
    }

    #[test]
    fn ghost_surface_synthesizes_state_fill_for_hover_and_press() {
        // Surfaces with no resting fill (`.ghost()`, inactive tab
        // triggers, `.outline()`) must still show interaction feedback.
        // The hover/press envelope mix is `fill.map(...)` which
        // collapses to `None` when there's nothing to lerp from, so
        // `apply_state` synthesizes a translucent ACCENT fill whose
        // alpha rises with hover and press.
        // `.ghost()` clears fill / stroke; a real tab trigger or
        // ghost button also carries a radius (the visual affordance
        // the synthesis gates on).
        let ghost = El::new(Kind::Custom("tab_trigger"))
            .ghost()
            .radius(tokens::RADIUS_SM);
        assert!(ghost.fill.is_none(), "ghost has no resting fill");

        let (rest_fill, ..) = apply_state(&ghost, 0.0, 0.0, &Palette::damascene_dark());
        assert_eq!(rest_fill, None, "no envelope, no synthesized fill");

        let (hover_fill, ..) = apply_state(&ghost, 1.0, 0.0, &Palette::damascene_dark());
        assert_eq!(
            hover_fill,
            Some(tokens::ACCENT.with_alpha(1.0)),
            "hover at peak fades the full ACCENT surface in (shadcn hover:bg-accent)",
        );

        let (press_fill, ..) = apply_state(&ghost, 1.0, 1.0, &Palette::damascene_dark());
        assert_eq!(
            press_fill,
            Some(tokens::ACCENT.with_alpha(1.0)),
            "press while hovered keeps the full accent surface",
        );
    }

    #[test]
    fn hover_alpha_fades_child_with_focusable_ancestor_envelope() {
        // A non-interactive child flagged with `hover_alpha` sits below
        // a focusable container. With no interaction anywhere, the
        // child paints at `rest` * its declared alpha. When the
        // container picks up hover, the cascade through the focusable
        // ancestor's subtree-interaction envelope animates the child's
        // effective alpha to `peak`.
        use crate::layout::layout;

        let make_tree = || {
            column([row([crate::stack([El::new(Kind::Custom("badge"))
                .width(Size::Fixed(14.0))
                .height(Size::Fixed(14.0))
                .fill(tokens::FOREGROUND)
                .hover_alpha(0.25, 1.0)])
            .key("container")
            .focusable()
            .width(Size::Fixed(120.0))
            .height(Size::Fixed(18.0))])])
            .padding(20.0)
        };

        // No hover: the child paints with alpha ≈ 0.25 * 255.
        {
            let mut tree = make_tree();
            let mut state = UiState::new();
            layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 200.0));
            state.set_animation_mode(crate::state::AnimationMode::Settled);
            state.tick_visual_animations(&mut tree, web_time::Instant::now(), &Palette::default());

            let ops = draw_ops(&tree, &state);
            let badge = find_quad(&ops, "badge").expect("badge quad");
            let DrawOp::Quad { uniforms, .. } = badge else {
                unreachable!()
            };
            let UniformValue::Color(fill) = uniforms.get("fill").expect("badge fill") else {
                panic!("expected color uniform");
            };
            // FOREGROUND is fully opaque in source; alpha after
            // composition should be ~0.25 (rest_opacity).
            assert!(
                (fill.a - 0.25).abs() <= 2.0 / 255.0,
                "rest opacity should hold the child near 0.25 alpha; got {}",
                fill.a,
            );
        }

        // Container hovered: the child's effective alpha rises to full.
        {
            let mut tree = make_tree();
            let mut state = UiState::new();
            layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 200.0));
            let container_target = state
                .target_of_key(&tree, "container")
                .expect("container target");
            state.hovered = Some(container_target);
            state.apply_to_state();
            state.set_animation_mode(crate::state::AnimationMode::Settled);
            state.tick_visual_animations(&mut tree, web_time::Instant::now(), &Palette::default());

            let ops = draw_ops(&tree, &state);
            let badge = find_quad(&ops, "badge").expect("badge quad");
            let DrawOp::Quad { uniforms, .. } = badge else {
                unreachable!()
            };
            let UniformValue::Color(fill) = uniforms.get("fill").expect("badge fill") else {
                panic!("expected color uniform");
            };
            assert_eq!(
                fill.a, 1.0,
                "ancestor hover should pull the child's alpha to full",
            );
        }
    }

    #[test]
    fn plot_emits_data_layer_and_chrome() {
        use crate::layout::layout;
        use crate::plot::{PlotSpec, Sample, Scale, SeriesHandle, line, scatter};
        let cpu = SeriesHandle::new(vec![
            Sample::new(0.0, 10.0),
            Sample::new(1.0, 30.0),
            Sample::new(2.0, 20.0),
        ]);
        let evt = SeriesHandle::new(vec![Sample::new(1.0, 25.0)]);
        let spec = PlotSpec::new()
            .x(Scale::linear())
            .y(Scale::linear())
            .add_mark(line(&cpu).width(2.0))
            .add_mark(scatter(&evt).size(5.0));
        let mut tree = crate::tree::plot(spec).key("p");

        let mut state = UiState::new();
        layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 300.0));
        state.prepare_plots(&tree);
        let ops = draw_ops(&tree, &state);

        // The data layer: a Scene3D op carrying the lowered line + point
        // geometry (line segments, scatter points, and the line's join discs).
        let scene = ops
            .iter()
            .find_map(|op| match op {
                DrawOp::Scene3D { scene, .. } => Some(scene),
                _ => None,
            })
            .expect("plot emits a Scene3D data layer");
        assert_eq!(scene.lines.len(), 1, "one line mark → one line draw");
        // two point draws: the scatter + the line's round join discs
        assert_eq!(scene.points.len(), 2);
        assert!(matches!(
            scene.camera.projection,
            crate::scene::Projection::Orthographic { .. }
        ));

        // Chrome: tick labels (themed glyph runs) and gridlines (quads).
        assert!(
            ops.iter().any(|op| matches!(op, DrawOp::GlyphRun { .. })),
            "plot emits tick labels"
        );
        assert!(
            ops.iter()
                .any(|op| matches!(op, DrawOp::Quad { id, .. } if id.contains("grid"))),
            "plot emits gridlines"
        );
    }

    #[test]
    fn plot_step_line_lowers_axis_aligned() {
        // A step-after mark lowers to horizontal holds + vertical risers
        // only — no diagonals — with the trailing constant run merged into
        // one segment and join discs only at actual corners.
        use crate::layout::layout;
        use crate::plot::{PlotSpec, Sample, Scale, SeriesHandle, line};
        let ch = SeriesHandle::new(vec![
            Sample::new(0.0, 0.0),
            Sample::new(1.0, 1.0),
            Sample::new(2.0, 0.0),
            Sample::new(3.0, 0.0),
            Sample::new(4.0, 0.0),
        ]);
        let spec = PlotSpec::new()
            .x(Scale::linear())
            .y(Scale::linear())
            .add_mark(line(&ch).step_after());
        let mut tree = crate::tree::plot(spec).key("p");

        let mut state = UiState::new();
        layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 300.0));
        state.prepare_plots(&tree);
        let ops = draw_ops(&tree, &state);

        let scene = ops
            .iter()
            .find_map(|op| match op {
                DrawOp::Scene3D { scene, .. } => Some(scene),
                _ => None,
            })
            .expect("plot emits a Scene3D data layer");
        let (lines, _) = scene.lines[0].geometry.snapshot();
        // Path: (0,0) → (1,0) → (1,1) → (2,1) → (2,0) → (4,0).
        assert_eq!(lines.segments.len(), 5, "merged tail: {:?}", lines.segments);
        for seg in &lines.segments {
            assert!(
                seg.start.x == seg.end.x || seg.start.y == seg.end.y,
                "axis-aligned only: {seg:?}"
            );
        }
        // Join discs at the 6 path vertices (corners + end caps), not at
        // the merged run's interior samples.
        let (joins, _) = scene.points[0].geometry.snapshot();
        assert_eq!(joins.points.len(), 6);
    }

    #[test]
    fn plot_zoomed_onto_empty_window_emits_no_geometry() {
        // A box-zoom (or pan) onto an x-range with no samples decimates/lowers
        // a line to zero segments (and zero join discs); emitting an empty
        // instance buffer would panic at draw (buffer slices can't be empty).
        // The plot must emit no line / point draws — only chrome — in that case.
        use crate::layout::layout;
        use crate::plot::{AxisView, PlotSpec, PlotView, Sample, Scale, SeriesHandle, line};
        // A dense series so decimation actually runs (len > buckets*2); a small
        // series is passed through unchanged and would lower off-screen instead.
        let cpu = SeriesHandle::new(
            (0..2000)
                .map(|i| Sample::new(i as f64, (i as f64 * 0.05).sin()))
                .collect::<Vec<_>>(),
        );
        let spec = PlotSpec::new()
            .x(Scale::linear())
            .y(Scale::linear())
            .add_mark(line(&cpu).width(2.0))
            .downsample(crate::plot::Decimation::MinMax);
        let mut tree = crate::tree::plot(spec).key("p");

        let mut state = UiState::new();
        layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 300.0));
        state.prepare_plots(&tree);
        // Park the view well past the data (x in [5000, 6000]); nothing visible.
        let id = state.plot_at(200.0, 150.0).expect("plot").0;
        state.set_plot_view(
            id,
            PlotView::new(AxisView::new(5000.0, 6000.0), AxisView::new(-1.0, 1.0)),
        );

        let ops = draw_ops(&tree, &state);
        let scene = ops
            .iter()
            .find_map(|op| match op {
                DrawOp::Scene3D { scene, .. } => Some(scene),
                _ => None,
            })
            .expect("plot still emits a Scene3D layer");
        assert!(scene.lines.is_empty(), "no line draws when window is empty");
        assert!(
            scene.points.is_empty(),
            "no join discs when window is empty"
        );
    }

    #[test]
    fn lane_plot_emits_bands_labels_and_separators() {
        use crate::layout::layout;
        use crate::plot::{Lane, PlotSpec, Sample, Scale, SeriesHandle, line};
        let ch0 = SeriesHandle::new(vec![Sample::new(0.0, 0.0), Sample::new(10.0, 1.0)]);
        let ch1 = SeriesHandle::new(vec![Sample::new(0.0, 1.0), Sample::new(10.0, 0.0)]);
        let vbus = SeriesHandle::new(vec![Sample::new(0.0, 2.0), Sample::new(10.0, 8.0)]);
        let spec = PlotSpec::new()
            .x(Scale::linear())
            .lane(Lane::digital("GP0", &ch0))
            .lane(Lane::digital("GP1", &ch1))
            .lane(Lane::new("VBUS").mark(line(&vbus)).y_window(0.0, 10.0));
        let mut tree = crate::tree::plot(spec).key("p");
        let mut state = UiState::new();
        layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 300.0));
        state.prepare_plots(&tree);
        let ops = draw_ops(&tree, &state);

        // Data layer: one line draw per lane, each lane's geometry confined
        // to its stack-space band (lane 0 topmost: band (2, 3)).
        let scene = ops
            .iter()
            .find_map(|op| match op {
                DrawOp::Scene3D { scene, .. } => Some(scene),
                _ => None,
            })
            .expect("lane plot emits a Scene3D data layer");
        assert_eq!(scene.lines.len(), 3, "one line draw per lane");
        let expected_bands = [(2.0, 3.0), (1.0, 2.0), (0.0, 1.0)];
        for (draw, (lo, hi)) in scene.lines.iter().zip(expected_bands) {
            let (data, _) = draw.geometry.snapshot();
            for seg in &data.segments {
                for y in [seg.start.y, seg.end.y] {
                    assert!(
                        (lo as f32) < y && y < (hi as f32),
                        "lane geometry stays inside its band ({lo},{hi}): {y}"
                    );
                }
            }
        }

        // Chrome: hairline separators at the two interior boundaries…
        let seps = ops.iter().filter(|op| op.id().contains("lane-sep")).count();
        assert_eq!(seps, 2, "separators at interior boundaries only");
        // …lane labels in the gutter…
        let labels: Vec<&str> = ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::GlyphRun { id, text, .. } if id.contains("lane-label") => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(labels, vec!["GP0", "GP1", "VBUS"]);
        // …and no numeric Y chrome at all.
        assert!(
            !ops.iter()
                .any(|op| op.id().contains("ytick") || op.id().contains("grid-y")),
            "no numeric Y ticks or Y gridlines on a lane plot"
        );
    }

    #[test]
    fn lane_plot_skips_offscreen_lanes() {
        use crate::layout::layout;
        use crate::plot::{Lane, PlotSpec, Sample, Scale, SeriesHandle};
        // 100 channels: the initial view clamps to a readable window, and
        // everything scrolled out must not decimate, lower, or upload.
        let mut spec = PlotSpec::new().x(Scale::linear());
        for i in 0..100 {
            let h = SeriesHandle::new(vec![Sample::new(0.0, 0.0), Sample::new(10.0, 1.0)]);
            spec = spec.lane(Lane::digital(format!("ch{i}"), &h));
        }
        let mut tree = crate::tree::plot(spec).key("p");
        let mut state = UiState::new();
        layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 300.0));
        state.prepare_plots(&tree);
        let view = state.plot_view_by_key("p").expect("view");
        assert_eq!(view.y.max, 100.0, "anchored at the top of the stack");
        let span = view.y.max - view.y.min;
        assert!(span < 15.0, "clamped to a readable window: {span}");

        let ops = draw_ops(&tree, &state);
        let scene = ops
            .iter()
            .find_map(|op| match op {
                DrawOp::Scene3D { scene, .. } => Some(scene),
                _ => None,
            })
            .expect("scene");
        let drawn = scene.lines.len();
        assert!(
            drawn >= span.floor() as usize && drawn <= span.ceil() as usize + 1,
            "only visible lanes lower: {drawn} draws for a {span}-lane window"
        );
        let labels = ops
            .iter()
            .filter(|op| op.id().contains("lane-label"))
            .count();
        assert!(labels <= drawn, "labels only for visible lanes: {labels}");
    }

    #[test]
    fn lane_plot_crosshair_reads_hovered_lane_only() {
        use crate::layout::layout;
        use crate::plot::{Lane, PlotSpec, Sample, Scale, SeriesHandle};
        let mk = || SeriesHandle::new(vec![Sample::new(0.0, 0.0), Sample::new(10.0, 1.0)]);
        let (a, b, c) = (mk(), mk(), mk());
        let spec = PlotSpec::new()
            .x(Scale::linear())
            .lane(Lane::digital("top", &a))
            .lane(Lane::digital("mid", &b))
            .lane(Lane::digital("bot", &c))
            .crosshair(true);
        let mut tree = crate::tree::plot(spec).key("p");
        let mut state = UiState::new();
        layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 300.0));
        state.prepare_plots(&tree);

        // Hover near the top of the data rect (stack ≈ 2.8 → lane 0).
        state.pointer_pos = Some((200.0, 30.0));
        let ops = draw_ops(&tree, &state);
        assert!(
            ops.iter().any(|op| op.id().ends_with(".xhair")),
            "rule appears"
        );
        let dots = ops
            .iter()
            .filter(|op| op.id().contains("xhair-dot"))
            .count();
        assert_eq!(dots, 1, "one dot: the hovered lane's trace only");
        let labels: Vec<&str> = ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::GlyphRun { id, text, .. } if id.contains("xhair-lb") => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(labels, vec!["top"], "the hovered lane's label only");

        // Hover the middle band instead.
        state.pointer_pos = Some((200.0, 150.0));
        let ops = draw_ops(&tree, &state);
        let labels: Vec<&str> = ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::GlyphRun { id, text, .. } if id.contains("xhair-lb") => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(labels, vec!["mid"]);

        // The data rect's very first pixel row unprojects to exactly the
        // stack total on a top-anchored view — it must read as lane 0, not
        // a dead strip (the top band closes its upper edge).
        state.pointer_pos = Some((200.0, 10.0)); // data_rect.y
        let ops = draw_ops(&tree, &state);
        let labels: Vec<&str> = ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::GlyphRun { id, text, .. } if id.contains("xhair-lb") => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(labels, vec!["top"], "no dead row at the exact top edge");
    }

    /// Palette colours are assigned lane-major over *declared* lanes, so a
    /// channel keeps its colour as the stack scrolls (skipped offscreen
    /// lanes still advance the index).
    #[test]
    fn lane_plot_colors_are_scroll_stable() {
        use crate::layout::layout;
        use crate::plot::{AxisView, Lane, PlotSpec, PlotView, Sample, Scale, SeriesHandle};
        let mut spec = PlotSpec::new().x(Scale::linear());
        for i in 0..10 {
            let h = SeriesHandle::new(vec![Sample::new(0.0, 0.0), Sample::new(10.0, 1.0)]);
            spec = spec.lane(Lane::digital(format!("ch{i}"), &h));
        }
        let mut tree = crate::tree::plot(spec).key("p");
        let mut state = UiState::new();
        layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 300.0));
        state.prepare_plots(&tree);

        let scene_of = |state: &UiState, tree: &El| {
            draw_ops(tree, state)
                .iter()
                .find_map(|op| match op {
                    DrawOp::Scene3D { scene, .. } => Some(scene.clone()),
                    _ => None,
                })
                .expect("scene")
        };
        let color_of = |draw: &crate::scene::LineDraw| {
            let (data, _) = draw.geometry.snapshot();
            data.segments[0].color
        };

        // Full stack: lines[k] is lane k.
        let full = scene_of(&state, &tree);
        assert_eq!(full.lines.len(), 10);
        let lane3_color = color_of(&full.lines[3]);

        // Scroll to a window showing lanes 3..=6 only (bands (9−i, 10−i)):
        // the first drawn line is lane 3 and keeps its colour.
        let id = state.plot_at(200.0, 150.0).expect("plot").0;
        let x = state.plot_view_by_key("p").expect("view").x;
        state.set_plot_view(id, PlotView::new(x, AxisView::new(3.0, 7.0)));
        let scrolled = scene_of(&state, &tree);
        assert_eq!(scrolled.lines.len(), 4, "lanes 3..=6 visible");
        assert_eq!(
            color_of(&scrolled.lines[0]),
            lane3_color,
            "lane 3 keeps its palette colour when it becomes the first drawn"
        );
    }

    /// la-web repro: epoch-seconds X (~1.78e9) with a manual ~1 s window.
    /// The lane traces must produce geometry — f64→f32 unit-scale issues
    /// would silently collapse every segment.
    #[test]
    fn lane_plot_draws_at_epoch_x_scale() {
        use crate::layout::layout;
        use crate::plot::{AxisView, Lane, PlotSpec, PlotView, Sample, Scale, SeriesHandle};
        let to = 1.784436762e9_f64;
        let mut spec = PlotSpec::new()
            .x(Scale::time())
            .downsample(crate::plot::Decimation::MinMax)
            .crosshair(true);
        let mut handles = Vec::new();
        for i in 0..23 {
            // The app's shape: excursion pulses inside a ~1.1 s window.
            let mut s = vec![Sample::new(to - 1.1, 0.0)];
            for k in 0..200 {
                let t = to - 1.1 + k as f64 * 0.005;
                s.push(Sample::new(t, 0.0));
                s.push(Sample::new(t + 0.0025, 1.0));
            }
            s.push(Sample::new(to, 0.0));
            let h = SeriesHandle::new(s);
            spec = spec.lane(Lane::digital(format!("GP{i}"), &h));
            handles.push(h);
        }
        let mut tree = crate::tree::plot(spec).key("wave");
        let mut state = UiState::new();
        layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 1600.0, 1000.0));
        state.prepare_plots(&tree);
        let id = state.plot_at(800.0, 500.0).expect("plot").0;
        let y = state.plot_view_by_key("wave").expect("view").y;
        state.set_plot_view(id, PlotView::new(AxisView::new(to - 1.1, to), y));
        let scene = draw_ops(&tree, &state)
            .iter()
            .find_map(|op| match op {
                DrawOp::Scene3D { scene, .. } => Some(scene.clone()),
                _ => None,
            })
            .expect("scene");
        assert!(!scene.lines.is_empty(), "lane traces draw at epoch X");
        // Segments must actually span the band, not collapse to points.
        let (data, _) = scene.lines[0].geometry.snapshot();
        assert!(!data.segments.is_empty());
        let width: f32 = data
            .segments
            .iter()
            .map(|s| (s.end[0] - s.start[0]).abs())
            .fold(0.0, f32::max);
        assert!(width > 0.0, "segments have horizontal extent");
    }

    /// The lane analogue of `plot_zoomed_onto_empty_window_emits_no_geometry`:
    /// an X window past all data lowers to zero segments and must push no
    /// empty instance buffers.
    #[test]
    fn lane_plot_empty_window_emits_no_geometry() {
        use crate::layout::layout;
        use crate::plot::{AxisView, Lane, PlotSpec, PlotView, Sample, Scale, SeriesHandle};
        let h = SeriesHandle::new(
            (0..2000)
                .map(|i| Sample::new(i as f64, f64::from(i % 2)))
                .collect::<Vec<_>>(),
        );
        let spec = PlotSpec::new()
            .x(Scale::linear())
            .lane(Lane::digital("ch", &h))
            .downsample(crate::plot::Decimation::MinMax);
        let mut tree = crate::tree::plot(spec).key("p");
        let mut state = UiState::new();
        layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 300.0));
        state.prepare_plots(&tree);
        let id = state.plot_at(200.0, 150.0).expect("plot").0;
        state.set_plot_view(
            id,
            PlotView::new(AxisView::new(5000.0, 6000.0), AxisView::new(0.0, 1.0)),
        );
        let scene = draw_ops(&tree, &state)
            .iter()
            .find_map(|op| match op {
                DrawOp::Scene3D { scene, .. } => Some(scene.clone()),
                _ => None,
            })
            .expect("scene");
        assert!(scene.lines.is_empty(), "no line draws for an empty window");
        assert!(scene.points.is_empty(), "no join discs either");
    }

    #[test]
    fn plot_crosshair_appears_on_hover() {
        use crate::layout::layout;
        use crate::plot::{PlotSpec, Sample, Scale, SeriesHandle, line};
        let cpu = SeriesHandle::new(vec![
            Sample::new(0.0, 0.0),
            Sample::new(1.0, 5.0),
            Sample::new(2.0, 2.0),
        ]);
        let mem = SeriesHandle::new(vec![
            Sample::new(0.0, 9.0),
            Sample::new(1.0, 8.0),
            Sample::new(2.0, 7.0),
        ]);
        let spec = PlotSpec::new()
            .x(Scale::linear())
            .y(Scale::linear())
            .add_mark(line(&cpu).label("CPU"))
            .add_mark(line(&mem).label("Memory"))
            .crosshair(true);
        let mut tree = crate::tree::plot(spec).key("p");
        let mut state = UiState::new();
        layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 300.0));
        state.prepare_plots(&tree);

        // No crosshair without a pointer over the data rect.
        let ops = draw_ops(&tree, &state);
        assert!(!ops.iter().any(|op| op.id().contains("xhair")));

        // Hovering shows the rule, a per-series dot, and a multi-series chip
        // with a header (x value) and a labelled value row for each series.
        state.pointer_pos = Some((200.0, 150.0));
        let ops = draw_ops(&tree, &state);
        assert!(
            ops.iter().any(|op| op.id().ends_with(".xhair")),
            "the vertical rule should appear on hover"
        );
        // One coloured dot per series.
        let dots = ops
            .iter()
            .filter(|op| op.id().contains("xhair-dot"))
            .count();
        assert_eq!(dots, 2, "a dot per series");
        // The header glyph (time/x value).
        assert!(
            ops.iter()
                .any(|op| matches!(op, DrawOp::GlyphRun { id, .. } if id.contains("xhair-head"))),
            "readout header should appear"
        );
        // Both series labels render in the chip.
        let labels: Vec<&str> = ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::GlyphRun { id, text, .. } if id.contains("xhair-lb") => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            labels.contains(&"CPU") && labels.contains(&"Memory"),
            "labels: {labels:?}"
        );
        // A value glyph per series.
        let values = ops
            .iter()
            .filter(|op| op.id().contains("xhair-val"))
            .count();
        assert_eq!(values, 2, "a value per series");
    }

    #[test]
    fn cursor_chip_floats_near_cursor_opposite_the_data() {
        use crate::layout::layout;
        use crate::plot::{AxisView, PlotSpec, PlotView, Sample, Scale, SeriesHandle, line};

        // A flat series at value `yval`; a fixed view so the dot's screen y is
        // deterministic. Returns the readout chip's rect for a centre hover.
        let probe = |yval: f64| -> Rect {
            let h = SeriesHandle::new(
                (0..50)
                    .map(|i| Sample::new(i as f64, yval))
                    .collect::<Vec<_>>(),
            );
            let spec = PlotSpec::new()
                .x(Scale::linear())
                .y(Scale::linear())
                .add_mark(line(&h).label("a"))
                .crosshair(true);
            let mut tree = crate::tree::plot(spec).key("p");
            let mut state = UiState::new();
            layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 300.0));
            state.prepare_plots(&tree);
            let id = state.plot_at(200.0, 150.0).expect("plot").0;
            state.set_plot_view(
                id,
                PlotView::new(AxisView::new(0.0, 49.0), AxisView::new(0.0, 100.0)),
            );
            state.pointer_pos = Some((200.0, 150.0));
            let ops = draw_ops(&tree, &state);
            ops.iter()
                .find_map(|op| match op {
                    DrawOp::Quad { id, rect, .. } if id.ends_with(".xhair-chip") => Some(*rect),
                    _ => None,
                })
                .expect("cursor chip")
        };

        // Low values → dot near the bottom → chip steered *above* the cursor,
        // and floating near it (not pinned to the plot's top edge, y≈10).
        let lo = probe(10.0);
        assert!(
            lo.y + lo.h <= 150.0,
            "low data → chip above the cursor: {lo:?}"
        );
        assert!(
            lo.y > 40.0,
            "chip floats near the cursor, not pinned to top: {lo:?}"
        );

        // High values → dot near the top → chip steered *below* the cursor.
        let hi = probe(90.0);
        assert!(hi.y >= 150.0, "high data → chip below the cursor: {hi:?}");
    }

    #[test]
    fn plot_legend_emits_swatch_and_label_per_series() {
        use crate::layout::layout;
        use crate::plot::{LegendPosition, PlotSpec, Sample, SeriesHandle, line};
        let a = SeriesHandle::new(vec![Sample::new(0.0, 0.0), Sample::new(1.0, 1.0)]);
        let b = SeriesHandle::new(vec![Sample::new(0.0, 2.0), Sample::new(1.0, 3.0)]);
        let spec = PlotSpec::new()
            .add_mark(line(&a).label("CPU"))
            .add_mark(line(&b)) // unlabelled → "Series 2"
            .legend(LegendPosition::TopRight);
        let mut tree = crate::tree::plot(spec).key("p");
        let mut state = UiState::new();
        layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 300.0));
        state.prepare_plots(&tree);
        let ops = draw_ops(&tree, &state);

        // Chip + one swatch fill per series.
        assert!(
            ops.iter().any(|op| op.id().ends_with(".legend")),
            "legend chip"
        );
        let swatches = ops
            .iter()
            .filter(|op| op.id().contains("legend-sw"))
            .count();
        assert_eq!(swatches, 2);
        let labels: Vec<&str> = ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::GlyphRun { id, text, .. } if id.contains("legend-lb") => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect();
        assert!(
            labels.contains(&"CPU") && labels.contains(&"Series 2"),
            "explicit + fallback labels: {labels:?}"
        );

        // No legend when unset.
        let spec2 = PlotSpec::new().add_mark(line(&a));
        let mut tree2 = crate::tree::plot(spec2).key("q");
        let mut state2 = UiState::new();
        layout(&mut tree2, &mut state2, Rect::new(0.0, 0.0, 400.0, 300.0));
        state2.prepare_plots(&tree2);
        let ops2 = draw_ops(&tree2, &state2);
        assert!(!ops2.iter().any(|op| op.id().contains("legend")));
    }

    #[test]
    fn hover_alpha_keeps_child_visible_while_self_hovered() {
        // Even with no ancestor hover, a keyed focusable child
        // carrying `hover_alpha` stays visible while the cursor is
        // directly on it — the cascade carries the parent's subtree
        // envelope down, and `max(inherited, self)` saturates when
        // either side fires.
        use crate::layout::layout;

        let mut tree = column([row([crate::stack([El::new(Kind::Custom("close"))
            .key("close")
            .focusable()
            .width(Size::Fixed(14.0))
            .height(Size::Fixed(14.0))
            .fill(tokens::FOREGROUND)
            .hover_alpha(0.0, 1.0)])
        .key("container")
        .focusable()
        .width(Size::Fixed(120.0))
        .height(Size::Fixed(18.0))])])
        .padding(20.0);

        let mut state = UiState::new();
        layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 200.0));
        // Hit-test only resolves to the deepest interactive target,
        // so cursor-on-close hovers the close, not the container.
        let close_target = state.target_of_key(&tree, "close").expect("close target");
        state.hovered = Some(close_target);
        state.apply_to_state();
        state.set_animation_mode(crate::state::AnimationMode::Settled);
        state.tick_visual_animations(&mut tree, web_time::Instant::now(), &Palette::default());

        let ops = draw_ops(&tree, &state);
        let close = find_quad(&ops, "close").expect("close quad");
        let DrawOp::Quad { uniforms, .. } = close else {
            unreachable!()
        };
        let UniformValue::Color(fill) = uniforms.get("fill").expect("close fill") else {
            panic!("expected color uniform");
        };
        assert_eq!(
            fill.a, 1.0,
            "self-hover should keep a hover_alpha element fully visible \
             even when no ancestor is hovered",
        );
    }

    #[test]
    fn hover_alpha_does_not_affect_unmarked_descendants() {
        // Sibling control: a sibling without `hover_alpha` paints at
        // its declared alpha regardless of ancestor hover, so the
        // modifier is opt-in and doesn't bleed.
        use crate::layout::layout;

        let mut tree = column([row([crate::stack([
            El::new(Kind::Custom("tagged"))
                .width(Size::Fixed(8.0))
                .height(Size::Fixed(8.0))
                .fill(tokens::FOREGROUND)
                .hover_alpha(0.0, 1.0),
            El::new(Kind::Custom("plain"))
                .width(Size::Fixed(8.0))
                .height(Size::Fixed(8.0))
                .fill(tokens::FOREGROUND),
        ])
        .key("container")
        .focusable()
        .width(Size::Fixed(120.0))
        .height(Size::Fixed(18.0))])])
        .padding(20.0);

        let mut state = UiState::new();
        layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 200.0));
        state.set_animation_mode(crate::state::AnimationMode::Settled);
        state.tick_visual_animations(&mut tree, web_time::Instant::now(), &Palette::default());

        let ops = draw_ops(&tree, &state);
        let tagged = find_quad(&ops, "tagged").expect("tagged quad");
        let plain = find_quad(&ops, "plain").expect("plain quad");
        let DrawOp::Quad {
            uniforms: tagged_u, ..
        } = tagged
        else {
            unreachable!()
        };
        let DrawOp::Quad {
            uniforms: plain_u, ..
        } = plain
        else {
            unreachable!()
        };
        let UniformValue::Color(t) = tagged_u.get("fill").unwrap() else {
            panic!()
        };
        let UniformValue::Color(p) = plain_u.get("fill").unwrap() else {
            panic!()
        };
        assert_eq!(t.a, 0.0, "tagged child invisible at rest with rest=0");
        assert_eq!(p.a, 1.0, "unmarked sibling unaffected");
    }

    #[test]
    fn hover_alpha_stays_revealed_when_focusable_descendant_is_hovered() {
        // gh#11. A non-focusable wrapper carrying `hover_alpha` (the
        // action-pill pattern) sits between a focusable card and the
        // focusable buttons inside it. With the cursor on a button, the
        // pill must stay revealed — the cascade reads the *card's*
        // subtree envelope, which sees the hovered button as a
        // descendant.
        use crate::layout::layout;

        let mut tree = column([row([crate::stack([
            // Pill wrapper: not keyed, not focusable, but carries
            // hover_alpha. Wraps two focusable buttons.
            El::new(Kind::Custom("pill"))
                .width(Size::Fixed(80.0))
                .height(Size::Fixed(20.0))
                .fill(tokens::FOREGROUND)
                .hover_alpha(0.0, 1.0)
                .axis(crate::tree::Axis::Row),
        ])
        .key("card")
        .focusable()
        .width(Size::Fixed(160.0))
        .height(Size::Fixed(40.0))])])
        .padding(20.0);
        // Drop two focusable button keys directly under the pill.
        tree.children[0].children[0].children[0]
            .children
            .push(El::new(Kind::Custom("play")).key("play").focusable());
        tree.children[0].children[0].children[0]
            .children
            .push(El::new(Kind::Custom("more")).key("more").focusable());

        let mut state = UiState::new();
        layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 200.0));
        // Hover the focusable descendant (button), not the card or
        // the pill background. Pre-fix this caused the pill to fade
        // out: card lost hover, pill inherited 0.0, descendant button
        // didn't reach the pill via the focusable-ancestor cascade.
        let play = state.target_of_key(&tree, "play").expect("play target");
        state.hovered = Some(play);
        state.apply_to_state();
        state.set_animation_mode(crate::state::AnimationMode::Settled);
        state.tick_visual_animations(&mut tree, web_time::Instant::now(), &Palette::default());

        let ops = draw_ops(&tree, &state);
        let pill = find_quad(&ops, "pill").expect("pill quad");
        let DrawOp::Quad { uniforms, .. } = pill else {
            unreachable!()
        };
        let UniformValue::Color(fill) = uniforms.get("fill").expect("pill fill") else {
            panic!("expected color uniform");
        };
        assert_eq!(
            fill.a, 1.0,
            "pill must stay fully revealed while a focusable descendant is hovered",
        );
    }

    #[test]
    fn hover_alpha_reveals_on_keyboard_focus_of_focusable_ancestor() {
        // gh#8. A close-× icon inside an inactive editor tab uses
        // `hover_alpha(0.0, 1.0)`. When the tab is keyboard-focused,
        // the close affordance must reveal so a keyboard-only user
        // sees that closing exists. Pre-fix `reveal_on_hover` only
        // read the hover envelope and the close stayed at α=0.
        use crate::layout::layout;

        let mut tree = column([row([crate::stack([El::new(Kind::Custom("close"))
            .key("close")
            .focusable()
            .width(Size::Fixed(14.0))
            .height(Size::Fixed(14.0))
            .fill(tokens::FOREGROUND)
            .hover_alpha(0.0, 1.0)])
        .key("tab")
        .focusable()
        .width(Size::Fixed(120.0))
        .height(Size::Fixed(28.0))])])
        .padding(20.0);

        let mut state = UiState::new();
        layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 200.0));
        let tab = state.target_of_key(&tree, "tab").expect("tab target");
        state.focused = Some(tab);
        state.focus_visible = true;
        state.apply_to_state();
        state.set_animation_mode(crate::state::AnimationMode::Settled);
        state.tick_visual_animations(&mut tree, web_time::Instant::now(), &Palette::default());

        let ops = draw_ops(&tree, &state);
        let close = find_quad(&ops, "close").expect("close quad");
        let DrawOp::Quad { uniforms, .. } = close else {
            unreachable!()
        };
        let UniformValue::Color(fill) = uniforms.get("fill").expect("close fill") else {
            panic!("expected color uniform");
        };
        assert_eq!(
            fill.a, 1.0,
            "keyboard focus on the tab should reveal the close affordance",
        );
    }

    #[test]
    fn hover_alpha_returns_to_rest_when_subtree_loses_interaction() {
        // Inverse of #11 / #8: once the cursor leaves the surrounding
        // interaction region, the affordance fades back to `rest`.
        use crate::layout::layout;

        let mut tree = column([
            row([crate::stack([El::new(Kind::Custom("badge"))
                .width(Size::Fixed(14.0))
                .height(Size::Fixed(14.0))
                .fill(tokens::FOREGROUND)
                .hover_alpha(0.25, 1.0)])
            .key("container")
            .focusable()
            .width(Size::Fixed(120.0))
            .height(Size::Fixed(18.0))]),
            // A second focusable that the cursor moves to. Its
            // subtree envelope rises but the badge's interaction
            // region (rooted at "container") does not.
            row([
                crate::stack([El::new(Kind::Custom("other_body")).width(Size::Fixed(80.0))])
                    .key("other")
                    .focusable()
                    .width(Size::Fixed(120.0))
                    .height(Size::Fixed(18.0)),
            ]),
        ])
        .padding(20.0);

        let mut state = UiState::new();
        layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 200.0));
        let other = state.target_of_key(&tree, "other").expect("other target");
        state.hovered = Some(other);
        state.apply_to_state();
        state.set_animation_mode(crate::state::AnimationMode::Settled);
        state.tick_visual_animations(&mut tree, web_time::Instant::now(), &Palette::default());

        let ops = draw_ops(&tree, &state);
        let badge = find_quad(&ops, "badge").expect("badge quad");
        let DrawOp::Quad { uniforms, .. } = badge else {
            unreachable!()
        };
        let UniformValue::Color(fill) = uniforms.get("fill").expect("badge fill") else {
            panic!("expected color uniform");
        };
        assert!(
            (fill.a - 0.25).abs() <= 2.0 / 255.0,
            "badge should be at rest opacity when interaction is on a sibling region; got {}",
            fill.a,
        );
    }

    fn find_quad<'a>(ops: &'a [DrawOp], id_substr: &str) -> Option<&'a DrawOp> {
        ops.iter().find(|op| op.id().contains(id_substr))
    }

    /// All quad ids carrying a `focus_color` uniform, in paint order.
    fn ringed_quad_ids(ops: &[DrawOp]) -> Vec<String> {
        ops.iter()
            .filter_map(|op| match op {
                DrawOp::Quad { id, uniforms, .. } if uniforms.get("focus_color").is_some() => {
                    Some(id.to_string())
                }
                _ => None,
            })
            .collect()
    }

    fn input_group_tree() -> El {
        use crate::widgets::input_group::{input_group, input_group_addon, input_group_text};
        use crate::widgets::text_input::text_input;
        let selection = crate::selection::Selection::default();
        column([input_group([
            input_group_addon(crate::icons::icon("search")),
            text_input("q", "hello", &selection),
            input_group_text("mm"),
        ])])
        .padding(20.0)
    }

    #[test]
    fn input_group_focus_ring_wraps_group_not_inner_input() {
        // CSS `:focus-within` end-to-end: focusing the de-chromed
        // inner input moves the stock focus ring to the GROUP quad —
        // one ring around the whole trough — and suppresses the
        // focused input's own ring (no second ring cutting through
        // the middle).
        use crate::layout::layout;

        let mut tree = input_group_tree();
        let mut state = UiState::new();
        layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 200.0));
        state.set_animation_mode(crate::state::AnimationMode::Settled);

        // Unfocused baseline: nothing carries focus uniforms.
        state.tick_visual_animations(&mut tree, web_time::Instant::now(), &Palette::default());
        let ops = draw_ops(&tree, &state);
        assert!(ringed_quad_ids(&ops).is_empty(), "no ring while unfocused",);

        // Click-focus the inner input (`focus_visible` stays false —
        // the group's `always_show_focus_ring` covers pointer focus,
        // matching a standalone text_input).
        state.focused = Some(state.target_of_key(&tree, "q").expect("q target"));
        assert!(!state.focus_visible);
        state.apply_to_state();
        state.tick_visual_animations(&mut tree, web_time::Instant::now(), &Palette::default());
        let ops = draw_ops(&tree, &state);

        let group_id = {
            fn find(n: &El) -> Option<&El> {
                if matches!(n.kind, Kind::Custom("input_group")) {
                    return Some(n);
                }
                n.children.iter().find_map(find)
            }
            find(&tree).expect("input_group node").computed_id.clone()
        };
        assert_eq!(
            ringed_quad_ids(&ops),
            vec![group_id.to_string()],
            "exactly one quad rings — the group, not the focused inner input",
        );

        // The group's ring uses the stock uniforms exactly as a
        // focused node's: full eased alpha (settled), outside
        // placement at RING_WIDTH.
        let DrawOp::Quad { uniforms, .. } = find_quad(&ops, "input_group").expect("group quad")
        else {
            unreachable!()
        };
        let UniformValue::Color(c) = uniforms.get("focus_color").expect("focus_color") else {
            panic!("focus_color must be a color uniform");
        };
        assert_eq!(c.a, tokens::RING.a, "settled ring at full envelope alpha");
        assert_eq!(
            uniforms.get("focus_width"),
            Some(&UniformValue::F32(tokens::RING_WIDTH)),
            "outside ring, stock width",
        );
    }

    #[test]
    fn input_group_ring_alpha_rides_the_eased_focus_envelope() {
        // Live mode, one 8 ms tick after focus arrives: the group ring
        // must be mid-fade — strictly between 0 and the settled alpha
        // — i.e. it follows the same eased FocusRing envelope as a
        // focused node's own ring rather than snapping.
        use crate::layout::layout;

        let mut tree = input_group_tree();
        let mut state = UiState::new();
        layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 200.0));
        let t0 = web_time::Instant::now();
        state.tick_visual_animations(&mut tree, t0, &Palette::default());

        state.focused = Some(state.target_of_key(&tree, "q").expect("q target"));
        state.apply_to_state();
        state.tick_visual_animations(
            &mut tree,
            t0 + std::time::Duration::from_millis(8),
            &Palette::default(),
        );
        let ops = draw_ops(&tree, &state);
        let ringed = ringed_quad_ids(&ops);
        assert_eq!(ringed.len(), 1, "only the group rings mid-fade");
        let DrawOp::Quad { uniforms, .. } = find_quad(&ops, &ringed[0]).expect("group quad") else {
            unreachable!()
        };
        let UniformValue::Color(c) = uniforms.get("focus_color").expect("focus_color") else {
            panic!("focus_color must be a color uniform");
        };
        assert!(
            c.a > 0.0 && c.a < tokens::RING.a,
            "ring alpha must be mid-flight on the eased envelope, got {}",
            c.a,
        );
    }

    #[test]
    fn state_follows_interactive_ancestor_borrows_envelopes() {
        // A child flagged with `state_follows_interactive_ancestor` —
        // the slider thumb pattern — borrows hover and press
        // envelopes from its focusable container, since hit-test
        // never resolves to it directly.
        use crate::layout::layout;

        let mut tree = column([row([crate::stack([El::new(Kind::Custom("thumb"))
            .key("thumb")
            .width(Size::Fixed(14.0))
            .height(Size::Fixed(14.0))
            .fill(tokens::FOREGROUND)
            .radius(tokens::RADIUS_PILL)
            .state_follows_interactive_ancestor()])
        .key("container")
        .focusable()
        .width(Size::Fixed(120.0))
        .height(Size::Fixed(18.0))])])
        .padding(20.0);
        let mut state = UiState::new();
        layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 200.0));

        // Drive the container into Press by setting both `pressed` and
        // `hovered` (post-fix gating requires hover==pressed for press
        // to fire) and snap envelopes via Settled mode.
        let container_target = state
            .target_of_key(&tree, "container")
            .expect("container target");
        state.hovered = Some(container_target.clone());
        state.pressed = Some(container_target);
        state.apply_to_state();
        state.set_animation_mode(crate::state::AnimationMode::Settled);
        state.tick_visual_animations(&mut tree, web_time::Instant::now(), &Palette::default());

        // The thumb's *own* envelopes stay zero — only the container
        // got the press. But via the cascade flag, the thumb's paint
        // sees the container's press envelope.
        let ops = draw_ops(&tree, &state);
        let thumb_op = ops
            .iter()
            .find(|op| op.id().contains("thumb"))
            .expect("thumb quad");
        let DrawOp::Quad { uniforms, .. } = thumb_op else {
            panic!("expected thumb quad");
        };
        let UniformValue::Color(thumb_fill) = uniforms.get("fill").expect("thumb fill") else {
            panic!("expected color uniform");
        };
        // Press mixes FOREGROUND toward BACKGROUND by
        // PRESS_MIX_TOWARD_BG. Without the cascade, the thumb would
        // paint at FOREGROUND unchanged.
        let expected = tokens::FOREGROUND.mix(tokens::BACKGROUND, tokens::PRESS_MIX_TOWARD_BG);
        assert_eq!(
            (thumb_fill.r, thumb_fill.g, thumb_fill.b),
            (expected.r, expected.g, expected.b),
            "flagged thumb borrows the container's press envelope",
        );
    }

    #[test]
    fn cross_leaf_selection_paints_a_band_on_each_spanned_leaf() {
        use crate::selection::{Selection, SelectionPoint, SelectionRange};

        let mut tree = column([
            crate::widgets::text::paragraph("First")
                .key("a")
                .selectable(),
            crate::widgets::text::paragraph("Second")
                .key("b")
                .selectable(),
            crate::widgets::text::paragraph("Third")
                .key("c")
                .selectable(),
        ])
        .padding(20.0);
        let mut state = UiState::new();
        crate::layout::layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 300.0));
        state.sync_selection_order(&tree);

        // anchor at byte 2 in "First", head at byte 3 in "Third":
        // span includes a partial of a, all of b, partial of c.
        state.current_selection = Selection {
            range: Some(SelectionRange {
                anchor: SelectionPoint::new("a", 2),
                head: SelectionPoint::new("c", 3),
            }),
        };

        let ops = draw_ops(&tree, &state);
        let band_ids: Vec<&str> = ops
            .iter()
            .filter_map(|op| {
                if let DrawOp::Quad { id, .. } = op
                    && id.contains("selection-band")
                {
                    Some(id.as_ref())
                } else {
                    None
                }
            })
            .collect();
        // One band per spanned leaf (3 leaves: a, b, c).
        assert_eq!(
            band_ids.len(),
            3,
            "cross-leaf selection should emit a band on each of {{a, b, c}}; got {band_ids:?}"
        );
    }

    #[test]
    fn mixed_inline_math_selection_band_uses_math_rect() {
        use crate::selection::{Selection, SelectionPoint, SelectionRange, SelectionSource};

        let object = "\u{fffc}";
        let visible = format!("Inline {object} math");
        let mut source = SelectionSource::new("Inline $\\frac{a+b}{c+d}$ math", visible.clone());
        let math_start = "Inline ".len();
        let math_end = math_start + object.len();
        source.push_span(0..math_start, 0.."Inline ".len(), false);
        source.push_span(
            math_start..math_end,
            "Inline $".len()..(source.source.len() - " math".len()),
            true,
        );
        source.push_span(
            math_end..visible.len(),
            (source.source.len() - " math".len())..source.source.len(),
            false,
        );

        let expr = crate::math::parse_tex(r"\frac{a+b}{c+d}").expect("fixture TeX parses");
        let mut tree = crate::text_runs([
            crate::text("Inline "),
            crate::math_inline(expr),
            crate::text(" math"),
        ])
        .key("p")
        .selectable()
        .selection_source(source)
        .padding(20.0);
        let mut state = UiState::new();
        crate::layout::layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 500.0, 200.0));
        state.sync_selection_order(&tree);
        state.current_selection = Selection {
            range: Some(SelectionRange {
                anchor: SelectionPoint::new("p", math_start),
                head: SelectionPoint::new("p", math_end),
            }),
        };

        let ops = draw_ops(&tree, &state);
        let bands: Vec<Rect> = ops
            .iter()
            .filter_map(|op| {
                if let DrawOp::Quad { id, rect, .. } = op
                    && id.contains("selection-band")
                {
                    Some(*rect)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(bands.len(), 1, "expected one atomic math band");
        let placeholder_width =
            crate::text::metrics::line_width(object, 16.0, FontWeight::Regular, false);
        assert!(
            bands[0].w > placeholder_width * 1.5,
            "inline math selection band should cover the rendered fraction box instead of the placeholder glyph, got {:?}",
            bands[0],
        );
    }

    #[test]
    fn source_backed_mono_inlines_measure_selection_with_mono_family() {
        use crate::selection::{Selection, SelectionPoint, SelectionRange, SelectionSource};

        let visible = "iiii\nwwww";
        let mut tree = crate::text_runs([
            crate::text("iiii").mono(),
            crate::hard_break(),
            crate::text("wwww").mono(),
        ])
        .mono()
        .font_size(16.0)
        .nowrap_text()
        .key("code")
        .selectable()
        .selection_source(SelectionSource::identity(visible))
        .padding(20.0);
        let mut state = UiState::new();
        crate::layout::layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 500.0, 200.0));
        state.sync_selection_order(&tree);

        let selected_band_width = |state: &mut UiState, start: usize, end: usize| {
            state.current_selection = Selection {
                range: Some(SelectionRange {
                    anchor: SelectionPoint::new("code", start),
                    head: SelectionPoint::new("code", end),
                }),
            };
            let ops = draw_ops(&tree, state);
            let bands: Vec<Rect> = ops
                .iter()
                .filter_map(|op| {
                    if let DrawOp::Quad { id, rect, .. } = op
                        && id.contains("selection-band")
                    {
                        Some(*rect)
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(bands.len(), 1, "expected one selected visual line");
            bands[0].w
        };

        let i_width = selected_band_width(&mut state, 0, 4);
        let w_width = selected_band_width(&mut state, 5, visible.len());
        assert!(
            (i_width - w_width).abs() <= 0.5,
            "mono code selection should measure equal-length lines equally; got iiii={i_width}, wwww={w_width}",
        );
    }

    #[test]
    fn source_backed_attributed_inlines_measure_selection_per_run_style() {
        use crate::selection::{Selection, SelectionPoint, SelectionRange, SelectionSource};

        let visible = "prefix iiii suffix";
        let code_start = "prefix ".len();
        let code_end = code_start + "iiii".len();
        let mut tree = crate::text_runs([
            crate::text("prefix "),
            crate::text("iiii").code(),
            crate::text(" suffix"),
        ])
        .font_size(16.0)
        .nowrap_text()
        .key("rich")
        .selectable()
        .selection_source(SelectionSource::identity(visible))
        .padding(20.0);
        let mut state = UiState::new();
        crate::layout::layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 500.0, 200.0));
        state.sync_selection_order(&tree);
        state.current_selection = Selection {
            range: Some(SelectionRange {
                anchor: SelectionPoint::new("rich", code_start),
                head: SelectionPoint::new("rich", code_end),
            }),
        };

        let ops = draw_ops(&tree, &state);
        let bands: Vec<Rect> = ops
            .iter()
            .filter_map(|op| {
                if let DrawOp::Quad { id, rect, .. } = op
                    && id.contains("selection-band")
                {
                    Some(*rect)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(bands.len(), 1, "expected one inline-code selection band");

        let regular_width = crate::text::metrics::line_width_with_family(
            "iiii",
            16.0,
            FontFamily::Inter,
            FontWeight::Regular,
            false,
        );
        let mono_width = crate::text::metrics::line_width_with_family(
            "iiii",
            16.0,
            FontFamily::Inter,
            FontWeight::Regular,
            true,
        );
        assert!(
            (bands[0].w - mono_width).abs() <= 0.75,
            "inline-code selection should use mono run width; band={:?}, mono={mono_width}, regular={regular_width}",
            bands[0],
        );
        assert!(
            bands[0].w > regular_width * 1.5,
            "regression guard: measuring the code run as regular text would be visibly too short"
        );
    }

    #[test]
    fn drag_select_through_runtime_paints_band_in_next_frame() {
        // End-to-end: simulate pointer_down + pointer_moved on a
        // selectable paragraph, then drive a fresh `prepare_layout`
        // and verify the band is in the resulting DrawOps. Catches
        // regressions where the runtime's per-frame updates would
        // overwrite the live selection or where the painter doesn't
        // see the manager's writes.
        use crate::event::{Pointer, PointerButton};
        use crate::runtime::{PrepareTimings, RunnerCore};

        let mut core = RunnerCore::new();
        let mut tree = column([crate::widgets::text::paragraph("Hello, world!")
            .key("p")
            .selectable()])
        .padding(20.0);
        let viewport = Rect::new(0.0, 0.0, 400.0, 200.0);
        // First prepare_layout populates the selection_order, etc.
        let mut t = PrepareTimings::default();
        let _ = core.prepare_layout(
            &mut tree,
            viewport,
            1.0,
            &mut t,
            RunnerCore::no_time_shaders,
        );
        // Snapshot so pointer events can hit-test against this frame.
        core.snapshot(&tree, &mut t);

        let p_rect = core.rect_of_key("p").expect("p rect");
        let cy = p_rect.y + p_rect.h * 0.5;
        let _ = core.pointer_down(Pointer::mouse(p_rect.x + 4.0, cy, PointerButton::Primary));
        // Drag to extend.
        let _ = core.pointer_moved(Pointer::moving(p_rect.x + p_rect.w - 8.0, cy));

        // Selection in UiState must be a non-collapsed range now.
        let sel = &core.ui_state.current_selection;
        let r = sel.range.as_ref().expect("selection set");
        assert!(
            r.anchor.byte != r.head.byte,
            "drag should extend head past anchor (anchor={}, head={})",
            r.anchor.byte,
            r.head.byte
        );

        // Re-run prepare_layout (the per-frame loop). The painter
        // should emit a selection band Quad on this frame.
        let mut t2 = PrepareTimings::default();
        let crate::runtime::LayoutPrepared { ops, .. } = core.prepare_layout(
            &mut tree,
            viewport,
            1.0,
            &mut t2,
            RunnerCore::no_time_shaders,
        );
        let bands: Vec<&DrawOp> = ops
            .iter()
            .filter(|op| matches!(op, DrawOp::Quad { id, .. } if id.contains("selection-band")))
            .collect();
        assert!(
            !bands.is_empty(),
            "after drag-select, prepare_layout should emit a selection band Quad"
        );
        // Verify the band's painted rect overlaps the leaf's painted
        // rect — otherwise the highlight is rendered, but off-screen.
        if let DrawOp::Quad { rect, .. } = bands[0] {
            assert!(
                rect.intersect(p_rect).is_some(),
                "band rect = {rect:?} doesn't overlap leaf rect = {p_rect:?}"
            );
        }
    }

    #[test]
    fn selectable_leaf_paints_selection_band_when_key_matches_active_selection() {
        use crate::selection::{Selection, SelectionPoint, SelectionRange};

        let mut tree = column([crate::widgets::text::paragraph("Hello, world!")
            .key("p")
            .selectable()])
        .padding(20.0);
        let mut state = UiState::new();
        crate::layout::layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 400.0, 200.0));
        // Pre-painter sanity: no current selection → no band.
        let ops_pre = draw_ops(&tree, &state);
        let bands_pre = ops_pre
            .iter()
            .filter(|op| matches!(op, DrawOp::Quad { id, .. } if id.contains("selection-band")))
            .count();
        assert_eq!(bands_pre, 0, "no band should paint when selection is empty");

        state.current_selection = Selection {
            range: Some(SelectionRange {
                anchor: SelectionPoint::new("p", 0),
                head: SelectionPoint::new("p", 5),
            }),
        };
        let ops = draw_ops(&tree, &state);
        let bands: Vec<&DrawOp> = ops
            .iter()
            .filter(|op| matches!(op, DrawOp::Quad { id, .. } if id.contains("selection-band")))
            .collect();
        assert!(
            !bands.is_empty(),
            "selection range over keyed selectable leaf should emit at least one band Quad"
        );
        if let DrawOp::Quad { rect, .. } = bands[0] {
            // Band must overlap the leaf's painted rect (positive area).
            assert!(rect.w > 0.0 && rect.h > 0.0, "band rect = {rect:?}");
        }
    }

    #[test]
    fn layout_only_focusable_container_does_not_synthesize_fill() {
        // The outer wrappers of `slider`, `switch`, and `resize_handle`
        // are `focusable` `stack(...)`s with no fill, no radius, and no
        // stroke — they exist purely to capture pointer/keyboard events
        // for the visible children below. Synthesizing a state fill
        // here would paint a translucent rectangle across the widget's
        // hit area on hover / press, competing with the actual thumb /
        // track / hairline. Gate the synthesis on the node having some
        // surface affordance of its own.
        let layout_only = El::new(Kind::Custom("slider")).focusable();
        assert!(layout_only.fill.is_none());
        assert_eq!(layout_only.radius, crate::tree::Corners::ZERO);
        assert!(layout_only.stroke.is_none());

        let (rest_fill, ..) = apply_state(&layout_only, 0.0, 0.0, &Palette::damascene_dark());
        let (hover_fill, ..) = apply_state(&layout_only, 1.0, 0.0, &Palette::damascene_dark());
        let (press_fill, ..) = apply_state(&layout_only, 1.0, 1.0, &Palette::damascene_dark());
        assert_eq!(rest_fill, None);
        assert_eq!(hover_fill, None);
        assert_eq!(press_fill, None);
    }

    #[test]
    fn solid_surface_keeps_envelope_mix_unchanged() {
        // Surfaces with a resting fill still go through the existing
        // lighten/darken envelope mix — the synthesized state fill only
        // kicks in when the resting fill is None.
        let solid = El::new(Kind::Custom("button")).fill(tokens::MUTED);
        let (rest_fill, ..) = apply_state(&solid, 0.0, 0.0, &Palette::damascene_dark());
        assert_eq!(rest_fill, Some(tokens::MUTED));

        let (hover_fill, ..) = apply_state(&solid, 1.0, 0.0, &Palette::damascene_dark());
        let expected = tokens::MUTED
            .mix(tokens::BACKGROUND, tokens::HOVER_MIX_TOWARD_BG)
            .with_alpha(tokens::MUTED.a);
        assert_eq!(
            hover_fill,
            Some(expected),
            "solid surfaces mix their fill toward the page background, \
             not synthesize a new one",
        );
    }

    #[test]
    fn state_envelope_composes_against_active_palette() {
        // Hover/press mixing must compose against the active
        // palette's rgb, not the token's compile-time dark fallback —
        // otherwise hover visuals are dark-derived even in light mode.
        // The light palette also proves the direction flip: dark-ish
        // muted on a white page *lightens* toward it.
        let solid = El::new(Kind::Custom("button")).fill(tokens::MUTED);
        let light = Palette::damascene_light();
        let (hover_fill, ..) = apply_state(&solid, 1.0, 0.0, &light);
        let expected = light
            .muted
            .mix(light.background, tokens::HOVER_MIX_TOWARD_BG)
            .with_alpha(light.muted.a);
        assert_eq!(
            hover_fill,
            Some(expected),
            "hover mix composes against the active palette's background",
        );
    }

    #[test]
    fn clip_sets_scissor_on_descendant_ops() {
        let mut root = column([row([
            button("Inside").key("inside"),
            button("Too wide").key("outside").width(Size::Fixed(300.0)),
        ])
        .clip()
        .width(Size::Fixed(120.0))]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 400.0, 100.0));

        let ops = draw_ops(&root, &state);
        let clipped = ops
            .iter()
            .find(|op| op.id().contains("outside"))
            .expect("outside button op");
        let DrawOp::Quad { scissor, .. } = clipped else {
            panic!("expected button surface quad");
        };
        assert_eq!(*scissor, Some(Rect::new(0.0, 0.0, 120.0, 32.0)));
    }

    /// `clip_margin` opens the scissor descendants are held to — on
    /// every side of a static clip, on the cross axis only of a
    /// scroll — and leaves the clip's own rect alone.
    #[test]
    fn clip_margin_opens_the_descendant_scissor() {
        let scissor_of = |root: &El, state: &UiState, key: &str| {
            let ops = draw_ops(root, state);
            let op = ops
                .iter()
                .find(|op| op.id().contains(key))
                .expect("the button's surface quad");
            let DrawOp::Quad { scissor, .. } = op else {
                panic!("expected a quad");
            };
            scissor.expect("scissored")
        };
        let lay = |mut root: El| {
            let mut state = UiState::new();
            crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 400.0, 200.0));
            (root, state)
        };
        let pad = |child: El| {
            column([child])
                .padding(10.0)
                .width(Size::Fixed(400.0))
                .height(Size::Fixed(200.0))
        };

        let (root, state) = lay(pad(column([button("Save").key("save")])
            .clip()
            .clip_margin(2.0)
            .height(Size::Fixed(60.0))));
        assert_eq!(
            scissor_of(&root, &state, "save"),
            Rect::new(8.0, 8.0, 384.0, 64.0),
            "a static clip opens on all four sides"
        );

        let (root, state) = lay(pad(
            crate::tree::scroll([button("Save").key("save")]).height(Size::Fixed(60.0))
        ));
        assert_eq!(
            scissor_of(&root, &state, "save"),
            Rect::new(
                10.0 - tokens::RING_WIDTH,
                10.0,
                380.0 + 2.0 * tokens::RING_WIDTH,
                60.0
            ),
            "scroll() opens left and right by the ring width, not top and bottom"
        );

        // A horizontal strip scrolls along the row, so the ring room
        // is above and below.
        let (root, state) = lay(pad(crate::tree::scroll([crate::tree::row([button(
            "Save",
        )
        .key("save")])
        .width(Size::Hug)])
        .axis(Axis::Row)
        .height(Size::Fixed(60.0))));
        assert_eq!(
            scissor_of(&root, &state, "save"),
            Rect::new(
                10.0,
                10.0 - tokens::RING_WIDTH,
                380.0,
                60.0 + 2.0 * tokens::RING_WIDTH
            ),
            "a row-axis scroll opens top and bottom instead"
        );

        // A clip collapsed to no height hides its content; the margin
        // must not reopen a sliver of it.
        let (root, state) = lay(pad(column([button("Save").key("save")])
            .clip()
            .clip_margin(2.0)
            .height(Size::Fixed(0.0))));
        let collapsed = scissor_of(&root, &state, "save");
        assert_eq!(collapsed.h, 0.0, "{collapsed:?}");
    }

    #[test]
    fn clip_does_not_scissor_the_nodes_own_chrome() {
        // `clip()` bounds descendants only: the clipping node's own
        // fill / stroke / shadow quad — painted outset by the shadow
        // band — keeps the *inherited* scissor, so a `.clip()` menu
        // panel or dialog keeps its drop shadow and full border.
        let mut root = column([column([button("Inside").key("inside")])
            .key("panel")
            .fill(crate::tokens::CARD)
            .stroke(crate::tokens::BORDER)
            .shadow(crate::tokens::SHADOW_MD)
            .clip()
            .width(Size::Fixed(120.0))
            .height(Size::Fixed(60.0))])
        .padding(40.0);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 400.0, 200.0));

        let ops = draw_ops(&root, &state);
        let quad_scissor = |suffix: &str| {
            ops.iter()
                .find_map(|op| match op {
                    DrawOp::Quad { id, scissor, .. } if id.ends_with(suffix) => Some(*scissor),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("no quad for {suffix}"))
        };
        assert_eq!(
            quad_scissor("[panel]"),
            None,
            "own chrome is not self-clipped"
        );
        assert_eq!(
            quad_scissor("[inside]"),
            Some(Rect::new(40.0, 40.0, 120.0, 60.0)),
            "descendants are clipped to the panel's layout rect"
        );
    }

    #[test]
    fn draw_ops_culls_text_fully_outside_inherited_clip() {
        let clipped = column([
            crate::widgets::text::text("visible").key("visible"),
            crate::tree::spacer().height(Size::Fixed(40.0)),
            crate::widgets::text::text("offscreen").key("offscreen"),
        ])
        .clip()
        .width(Size::Fixed(200.0))
        .height(Size::Fixed(24.0));
        let mut root = column([clipped]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 240.0, 80.0));

        let mut stats = DrawOpsStats::default();
        let ops = draw_ops_with_theme_and_stats(&root, &state, &Theme::default(), &mut stats);

        assert_eq!(stats.culled_text_ops, 1);
        assert!(
            ops.iter().any(|op| op.id().contains("visible")),
            "visible text still emits a draw op"
        );
        assert!(
            !ops.iter().any(|op| op.id().contains("offscreen")),
            "fully clipped text should not reach draw ops"
        );
    }

    #[cfg(all(feature = "inter", feature = "jetbrains-mono"))]
    #[test]
    fn inline_code_wraps_to_the_height_used_by_the_atlas() {
        let mut root = crate::column([crate::text_runs([
            crate::text("How long we keep it.").bold(),
            crate::text(" Per the retention schedule in "),
            crate::text("docs/data-retention.md").mono(),
            crate::text(", which this notice incorporates."),
        ])
        .wrap_text()
        .width(Size::Fill(1.0))]);
        let mut state = UiState::new();
        let mut atlas = crate::text::atlas::GlyphAtlas::new();
        // Warm the cache with the same words in proportional type first.
        for (width, mono) in [(376.0, false), (376.0, true), (260.0, true), (420.0, true)] {
            root.children[0].children[2].font_mono = mono;
            crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, width, 600.0));
            let ops = draw_ops(&root, &state);
            let DrawOp::AttributedText {
                runs,
                rect,
                size,
                line_height,
                wrap,
                anchor,
                layout,
                ..
            } = ops
                .iter()
                .find(|op| matches!(op, DrawOp::AttributedText { .. }))
                .unwrap()
            else {
                unreachable!()
            };
            let spans: Vec<_> = runs
                .iter()
                .map(|(s, style)| (s.as_str(), style.clone()))
                .collect();
            let shaped = atlas.shape_runs_with_line_height(
                &spans,
                *size,
                *line_height,
                *wrap,
                *anchor,
                Some(rect.w),
            );
            if width == 376.0 && mono {
                assert_eq!(shaped.layout.lines.len(), 3, "issue #172");
            }
            assert_eq!(rect.h, shaped.layout.height, "width {width}");
            assert_eq!(
                layout.lines.len(),
                shaped.layout.lines.len(),
                "width {width}"
            );
        }
    }

    #[test]
    fn inline_text_bg_propagates_to_run_style() {
        // text_runs([..text("hit").background(...)..]) flows into the
        // Inlines collector and lands on the per-run RunStyle.bg of
        // the AttributedText draw op. Other runs keep `bg: None`.
        let highlight = Color::srgb_u8(220, 200, 60);
        let mut root = crate::text_runs([
            crate::text("plain "),
            crate::text("marked").background(highlight),
            crate::text(" rest"),
        ]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 320.0, 80.0));

        let ops = draw_ops(&root, &state);
        let DrawOp::AttributedText { runs, .. } = ops
            .iter()
            .find(|op| matches!(op, DrawOp::AttributedText { .. }))
            .expect("attr op")
        else {
            unreachable!()
        };
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0].1.bg, None);
        assert_eq!(runs[1].1.bg, Some(highlight));
        assert_eq!(runs[2].1.bg, None);
    }

    #[test]
    fn text_align_center_emits_middle_anchor() {
        let mut root = crate::text("Centered").center_text();
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 200.0, 80.0));

        let ops = draw_ops(&root, &state);
        let DrawOp::GlyphRun { anchor, .. } = &ops[0] else {
            panic!("expected glyph run");
        };
        assert_eq!(*anchor, TextAnchor::Middle);
    }

    #[test]
    fn paragraph_emits_wrapped_glyph_run() {
        let mut root = crate::paragraph("This sentence should wrap in a narrow box.")
            .width(Size::Fixed(120.0));
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 120.0, 120.0));

        let ops = draw_ops(&root, &state);
        let DrawOp::GlyphRun { wrap, .. } = &ops[0] else {
            panic!("expected glyph run");
        };
        assert_eq!(*wrap, TextWrap::Wrap);
    }

    #[test]
    fn inline_math_batches_same_style_text_runs() {
        let expr = crate::math::parse_tex("x_1+x_2").expect("valid tex");
        let mut root = crate::text_runs([
            crate::text("Alpha beta gamma "),
            crate::math_inline(expr),
            crate::text(" delta epsilon"),
        ])
        .width(Size::Fixed(600.0));
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 600.0, 80.0));

        let ops = draw_ops(&root, &state);
        let inline_runs: Vec<(&str, Rect)> = ops
            .iter()
            .filter_map(|op| {
                let DrawOp::GlyphRun { id, text, rect, .. } = op else {
                    return None;
                };
                if id.contains(".inline-text.") {
                    return Some((text.as_str(), *rect));
                }
                None
            })
            .collect();

        assert_eq!(inline_runs.len(), 2);
        assert_eq!(inline_runs[0].0, "Alpha beta gamma ");
        assert_eq!(inline_runs[1].0, "delta epsilon");
        assert!(
            inline_runs[1].1.x > inline_runs[0].1.right(),
            "post-math text keeps the leading-space advance without painting a separate space run"
        );
    }

    #[test]
    fn inline_math_uses_line_ascent_for_mixed_baseline() {
        let expr = crate::math::parse_tex(r"\frac{a+b}{c+d}").expect("valid tex");
        let mut root = crate::text_runs([
            crate::text("Before "),
            crate::math_inline(expr),
            crate::text(" after"),
        ])
        .width(Size::Fixed(600.0));
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 600.0, 120.0));

        let ops = draw_ops(&root, &state);
        let min_math_y = ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::GlyphRun { id, rect, .. } if id.contains(".math-glyph.") => Some(rect.y),
                DrawOp::Quad { id, rect, .. } if id.contains(".math-rule.") => Some(rect.y),
                DrawOp::Vector { id, rect, .. } if id.contains(".math-") => Some(rect.y),
                _ => None,
            })
            .fold(f32::INFINITY, f32::min);

        assert!(
            min_math_y >= -3.0,
            "built-up inline math should sit inside the line box, min y = {min_math_y}"
        );
    }

    #[test]
    fn mixed_inline_wrap_paint_stays_inside_layout_height() {
        let expr = crate::math::parse_tex(r"\frac{a+b}{c+d}").expect("valid tex");
        let mut root = crate::text_runs([
            crate::text("Alpha beta "),
            crate::math_inline(expr),
            crate::text(" after wrap"),
        ])
        .width(Size::Fixed(116.0));
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 116.0, 200.0));

        let root_rect = root.computed_rect;
        let ops = draw_ops(&root, &state);
        let paint_bounds = mixed_inline_paint_bounds(&ops).expect("mixed inline paint bounds");

        assert!(
            paint_bounds.bottom() <= root_rect.bottom() + 3.0,
            "paint bounds {paint_bounds:?} should fit layout rect {root_rect:?}"
        );
    }

    #[test]
    fn mixed_inline_hard_break_paint_stays_inside_layout_height() {
        let expr = crate::math::parse_tex(r"\frac{a+b}{c+d}").expect("valid tex");
        let mut root = crate::text_runs([
            crate::text("Before "),
            crate::math_inline(expr),
            crate::hard_break(),
            crate::text("after"),
        ])
        .width(Size::Fixed(400.0));
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 400.0, 200.0));

        let root_rect = root.computed_rect;
        let ops = draw_ops(&root, &state);
        let paint_bounds = mixed_inline_paint_bounds(&ops).expect("mixed inline paint bounds");

        assert!(
            paint_bounds.bottom() <= root_rect.bottom() + 3.0,
            "paint bounds {paint_bounds:?} should fit layout rect {root_rect:?}"
        );
    }

    fn mixed_inline_paint_bounds(ops: &[DrawOp]) -> Option<Rect> {
        let mut bounds: Option<Rect> = None;
        for op in ops {
            let candidate = match op {
                DrawOp::GlyphRun { id, rect, .. }
                    if id.contains(".inline-text.") || id.contains(".math-glyph.") =>
                {
                    Some(*rect)
                }
                DrawOp::Quad { id, rect, .. } if id.contains(".math-rule.") => Some(*rect),
                DrawOp::Vector { id, rect, .. } if id.contains(".math-") => Some(*rect),
                _ => None,
            };
            if let Some(rect) = candidate {
                bounds = Some(match bounds {
                    Some(prev) => union_rect(prev, rect),
                    None => rect,
                });
            }
        }
        bounds
    }

    fn union_rect(a: Rect, b: Rect) -> Rect {
        let left = a.x.min(b.x);
        let top = a.y.min(b.y);
        let right = a.right().max(b.right());
        let bottom = a.bottom().max(b.bottom());
        Rect::new(left, top, right - left, bottom - top)
    }

    #[test]
    fn border_b_emits_edge_quad_after_surface() {
        let mut root = column([column(Vec::<El>::new())
            .fill(tokens::CARD)
            .border_b()
            .width(Size::Fixed(200.0))
            .height(Size::Fixed(50.0))]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 200.0, 50.0));

        let ops = draw_ops(&root, &state);
        let surface_idx = ops
            .iter()
            .position(
                |op| matches!(op, DrawOp::Quad { id, .. } if !id.contains(".border-") && id.contains("group")),
            )
            .expect("surface quad");
        let (border_idx, rect, uniforms) = ops
            .iter()
            .enumerate()
            .find_map(|(i, op)| match op {
                DrawOp::Quad {
                    id, rect, uniforms, ..
                } if id.ends_with(".border-b") => Some((i, *rect, uniforms)),
                _ => None,
            })
            .expect("border-b quad");
        assert_eq!(
            border_idx,
            surface_idx + 1,
            "edge quad rides immediately after the surface quad"
        );
        // Bottom 1px band, inside the rect.
        assert_eq!((rect.x, rect.y, rect.w, rect.h), (0.0, 49.0, 200.0, 1.0));
        // Default color is the resolved BORDER token.
        let Some(UniformValue::Color(c)) = uniforms.get("fill") else {
            panic!("border quad carries a fill uniform");
        };
        let expected = Theme::default().resolve(tokens::BORDER);
        assert_eq!(
            (c.r, c.g, c.b, c.a),
            (expected.r, expected.g, expected.b, expected.a)
        );
        // No other sides were requested.
        assert!(
            !ops.iter().any(|op| matches!(op, DrawOp::Quad { id, .. }
                if id.ends_with(".border-t") || id.ends_with(".border-l") || id.ends_with(".border-r"))),
            "only the bottom edge should be emitted"
        );
    }

    #[test]
    fn rounded_partial_borders_are_scissored_stroke_rings() {
        // With rounded corners a bordered side is painted as a stroke
        // ring (CSS: outer radius r, inner r − w) scissored to the
        // side's band, so the two quarter arcs the side owns carry the
        // border instead of the bare fill the old edge quads left.
        let mut root = column([column(Vec::<El>::new())
            .border_b()
            .border_l()
            .border_color(tokens::PRIMARY)
            .radius(8.0)
            .width(Size::Fixed(100.0))
            .height(Size::Fixed(40.0))]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 100.0, 40.0));

        let ops = draw_ops(&root, &state);
        let quad = |suffix: &str| {
            ops.iter()
                .find_map(|op| match op {
                    DrawOp::Quad {
                        id,
                        rect,
                        scissor,
                        uniforms,
                        ..
                    } if id.ends_with(suffix) => Some((*rect, *scissor, uniforms)),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("expected {suffix} quad"))
        };
        let (b, scissor, uniforms) = quad(".border-b");
        // The quad spans the whole box; the band limits it to the
        // bottom edge plus its arcs (max adjacent radius + 1).
        assert_eq!((b.x, b.y, b.w, b.h), (0.0, 0.0, 100.0, 40.0));
        let scissor = scissor.expect("bottom band scissor");
        assert_eq!(
            (scissor.x, scissor.y, scissor.w, scissor.h),
            (0.0, 31.0, 100.0, 9.0)
        );
        assert!(uniforms.get("fill").is_none(), "a border ring has no fill");
        let Some(UniformValue::Color(c)) = uniforms.get("stroke") else {
            panic!("stroke uniform");
        };
        let expected = Theme::default().resolve(tokens::PRIMARY);
        assert_eq!((c.r, c.g, c.b), (expected.r, expected.g, expected.b));
        assert_eq!(uniforms.get("stroke_width"), Some(&UniformValue::F32(1.0)));
        // Stroke centred on the half-width inset box: radii r − w/2.
        assert_eq!(
            uniforms.get("radii"),
            Some(&UniformValue::Vec4([7.5, 7.5, 7.5, 7.5]))
        );
        assert_eq!(
            uniforms.get("inner_rect"),
            Some(&UniformValue::Vec4([0.5, 0.5, 99.0, 39.0]))
        );
        let (_, scissor, _) = quad(".border-l");
        let scissor = scissor.expect("left band scissor");
        assert_eq!(
            (scissor.x, scissor.y, scissor.w, scissor.h),
            (0.0, 0.0, 9.0, 40.0)
        );
        assert!(
            !ops.iter().any(|op| matches!(op, DrawOp::Quad { id, .. }
                if id.ends_with(".border-t") || id.ends_with(".border-r") || id.ends_with(".border"))),
            "only the two requested sides are emitted"
        );
    }

    #[test]
    fn rounded_uniform_borders_collapse_to_one_ring() {
        // `border: 1px solid` from the importer, or `border_widths(1.0)`:
        // four equal sides on a rounded box are one unscissored ring.
        let mut root = column([column(Vec::<El>::new())
            .border_widths(1.0)
            .radius(8.0)
            .width(Size::Fixed(100.0))
            .height(Size::Fixed(40.0))]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 100.0, 40.0));
        let ops = draw_ops(&root, &state);
        let rings: Vec<_> = ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Quad {
                    id,
                    scissor,
                    uniforms,
                    ..
                } if id.contains(".border") => Some((id.to_string(), *scissor, uniforms)),
                _ => None,
            })
            .collect();
        assert_eq!(rings.len(), 1, "one ring, got {rings:?}");
        let (id, scissor, uniforms) = &rings[0];
        assert!(id.ends_with(".border"), "{id}");
        assert!(scissor.is_none(), "the full ring needs no band");
        assert!(uniforms.get("fill").is_none());
        assert_eq!(uniforms.get("stroke_width"), Some(&UniformValue::F32(1.0)));
    }

    #[test]
    fn padding_on_text_node_insets_glyph_rect() {
        // Regression: `text("X").padding(...)` used to inflate the
        // node's intrinsic size but emit the GlyphRun against the full
        // (uninset) layout rect, so glyphs anchored at the parent's
        // edge whenever Stretch flattened the Hug width. The fix is
        // for draw_ops to inset the glyph rect by `node.padding`,
        // making text padding behave the same as container padding.
        let mut root = column([crate::text("Chat").padding(Sides::xy(12.0, 8.0))])
            .width(Size::Fixed(320.0))
            .height(Size::Fill(1.0));
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 320.0, 600.0));

        let ops = draw_ops(&root, &state);
        let DrawOp::GlyphRun { rect, .. } = ops
            .iter()
            .find(|op| matches!(op, DrawOp::GlyphRun { .. }))
            .expect("text node emits a glyph run")
        else {
            unreachable!()
        };
        // Column stretched the text element to 320×(text_height + 16);
        // the glyph rect should be inset by the padding on each side.
        assert!(
            (rect.x - 12.0).abs() < 1e-3,
            "glyph rect.x = {}, expected 12 (left padding)",
            rect.x,
        );
        assert!(
            (rect.w - (320.0 - 24.0)).abs() < 1e-3,
            "glyph rect.w = {}, expected 296 (320 minus 12+12)",
            rect.w,
        );
        assert!(
            (rect.y - 8.0).abs() < 1e-3,
            "glyph rect.y = {}, expected 8 (top padding)",
            rect.y,
        );
    }

    #[test]
    fn padding_on_icon_node_insets_icon_rect() {
        // Same fix applies to icon nodes: the centered icon should
        // center in the inset rect, not the full layout rect. Override
        // the Fixed width that `icon_size(...)` sets so the padding
        // has room — without the override, padding(20) on a 16-wide
        // element would produce a negative inset.
        let mut root = column([crate::icon(IconName::Folder)
            .icon_size(crate::tokens::ICON_SM)
            .width(Size::Fixed(80.0))
            .height(Size::Fixed(40.0))
            .padding(Sides::xy(20.0, 0.0))]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 100.0, 100.0));

        let ops = draw_ops(&root, &state);
        let DrawOp::Icon { rect, .. } = ops
            .iter()
            .find(|op| matches!(op, DrawOp::Icon { .. }))
            .expect("icon node emits an icon op")
        else {
            unreachable!()
        };
        // Element 80×40, inner after Sides::xy(20, 0) → (20, 0, 40, 40),
        // inner.center_x() = 40, 16px icon → x = 32.
        assert!(
            (rect.x - 32.0).abs() < 1e-3,
            "icon rect.x = {}, expected 32 (centered in inset rect)",
            rect.x,
        );
    }

    #[test]
    fn image_intrinsic_is_natural_pixel_size() {
        let pixels = vec![0u8; 80 * 40 * 4];
        let img = crate::image::Image::from_rgba8(80, 40, pixels);
        let el = crate::tree::image(img);
        let (w, h) = crate::layout::intrinsic(&el);
        assert!((w - 80.0).abs() < 1e-3, "intrinsic w = {w}");
        assert!((h - 40.0).abs() < 1e-3, "intrinsic h = {h}");
    }

    #[test]
    fn image_emits_draw_op_with_fit_projection() {
        // 100×50 image into a 400×400 box with Cover: dest = 800×400.
        let pixels = vec![0u8; 100 * 50 * 4];
        let img = crate::image::Image::from_rgba8(100, 50, pixels);
        let mut root = crate::row([crate::tree::image(img)
            .image_fit(crate::image::ImageFit::Cover)
            .width(Size::Fixed(400.0))
            .height(Size::Fixed(400.0))]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 600.0, 600.0));
        let ops = draw_ops(&root, &state);
        let img_op = ops
            .iter()
            .find(|op| matches!(op, DrawOp::Image { .. }))
            .expect("image El emits a DrawOp::Image");
        let DrawOp::Image {
            rect, scissor, fit, ..
        } = img_op
        else {
            unreachable!()
        };
        assert_eq!(*fit, crate::image::ImageFit::Cover);
        // Cover scale = max(400/100, 400/50) = 8 → 800×400 dest.
        assert!((rect.w - 800.0).abs() < 1e-3, "rect.w = {}", rect.w);
        assert!((rect.h - 400.0).abs() < 1e-3, "rect.h = {}", rect.h);
        // Scissor clamps to content (400×400 box) so the horizontal
        // overflow is cropped without an explicit `.clip()`.
        let s = scissor.expect("image draw op carries a scissor");
        assert!((s.w - 400.0).abs() < 1e-3, "scissor.w = {}", s.w);
        assert!((s.h - 400.0).abs() < 1e-3, "scissor.h = {}", s.h);
    }

    #[test]
    fn image_fully_outside_inherited_clip_emits_zero_scissor_not_none() {
        // Regression: an image El whose computed rect falls fully
        // outside an ancestor `clip()` must not paint past the clip.
        // The previous open-coded `s.intersect(inner)` returned `None`
        // when the rects didn't overlap, and `scissor: None` is
        // interpreted downstream as "no scissor" — so the image
        // painted full-bleed against the framebuffer instead of being
        // dropped. The fix routes through `intersect_scissor`, which
        // hands back `Some(Rect::zero)` and lets the renderer skip
        // the draw via its `phys.w == 0 || phys.h == 0` guard.
        //
        // Repro: a clipped row whose first child (Fixed 150) pushes
        // the second image child entirely past the row's right edge.
        let pixels = vec![0u8; 10 * 10 * 4];
        let img = crate::image::Image::from_rgba8(10, 10, pixels);
        // Wrap the clipped row in a column so the layout entry point
        // doesn't paste the viewport rect onto the row itself —
        // `layout()` forces the root rect to the viewport regardless
        // of the El's stated width/height, which collapses the
        // overflow we want to repro.
        let mut root = crate::column([crate::row([
            crate::column(Vec::<El>::new())
                .width(Size::Fixed(150.0))
                .height(Size::Fixed(50.0)),
            crate::tree::image(img)
                .width(Size::Fixed(60.0))
                .height(Size::Fixed(50.0)),
        ])
        .width(Size::Fixed(100.0))
        .height(Size::Fixed(100.0))
        .clip()]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 400.0, 200.0));
        let ops = draw_ops(&root, &state);
        let DrawOp::Image { scissor, .. } = ops
            .iter()
            .find(|op| matches!(op, DrawOp::Image { .. }))
            .expect("image El still emits a DrawOp::Image when fully clipped")
        else {
            unreachable!()
        };
        let s = scissor.expect(
            "scissor must be Some(_) so the renderer drops the draw — \
             None would let it paint past the ancestor clip",
        );
        assert!(
            s.w <= 0.0 || s.h <= 0.0,
            "image fully outside ancestor clip must yield a zero-sized scissor, got {s:?}",
        );
    }

    #[test]
    fn image_tint_propagates_with_opacity() {
        let pixels = vec![0u8; 4 * 4 * 4];
        let img = crate::image::Image::from_rgba8(4, 4, pixels);
        let mut root = crate::tree::image(img)
            .image_tint(Color::srgb_u8(200, 100, 50))
            .opacity(0.5);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 100.0, 100.0));
        let ops = draw_ops(&root, &state);
        let DrawOp::Image { tint, .. } = ops
            .iter()
            .find(|op| matches!(op, DrawOp::Image { .. }))
            .expect("image emits draw op")
        else {
            unreachable!()
        };
        let tint = tint.expect("image_tint set, draw op carries tint");
        // Opacity halves the alpha channel of the tint (255 → 128).
        let [tr, tg, tb, ta] = tint.to_srgb_u8a();
        assert_eq!(ta, 128, "tint.a after 0.5 opacity = {ta}");
        assert_eq!((tr, tg, tb), (200, 100, 50));
    }

    /// Stub backend used by the surface-emission test. Nothing
    /// inspects the texture at this layer, so the impl is minimal.
    #[derive(Debug)]
    struct StubAppTextureBackend {
        id: crate::surface::AppTextureId,
        size: (u32, u32),
    }

    impl crate::surface::AppTextureBackend for StubAppTextureBackend {
        fn id(&self) -> crate::surface::AppTextureId {
            self.id
        }
        fn size_px(&self) -> (u32, u32) {
            self.size
        }
        fn format(&self) -> crate::surface::SurfaceFormat {
            crate::surface::SurfaceFormat::Rgba8UnormSrgb
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    fn stub_app_texture(w: u32, h: u32) -> crate::surface::AppTexture {
        crate::surface::AppTexture::from_backend(std::sync::Arc::new(StubAppTextureBackend {
            id: crate::surface::next_app_texture_id(),
            size: (w, h),
        }))
    }

    #[test]
    fn surface_emits_app_texture_op_filling_rect() {
        let tex = stub_app_texture(64, 32);
        let mut root = crate::row([crate::tree::surface(tex)
            .width(Size::Fixed(200.0))
            .height(Size::Fixed(100.0))
            .surface_alpha(crate::surface::SurfaceAlpha::Opaque)]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 400.0, 400.0));
        let ops = draw_ops(&root, &state);
        let surf_op = ops
            .iter()
            .find(|op| matches!(op, DrawOp::AppTexture { .. }))
            .expect("Kind::Surface emits a DrawOp::AppTexture");
        let DrawOp::AppTexture {
            rect,
            scissor,
            alpha,
            fit,
            transform,
            ..
        } = surf_op
        else {
            unreachable!()
        };
        // Default surface_fit is Fill — rect matches the content rect 1:1.
        assert_eq!(*fit, crate::image::ImageFit::Fill);
        assert!((rect.w - 200.0).abs() < 1e-3, "rect.w = {}", rect.w);
        assert!((rect.h - 100.0).abs() < 1e-3, "rect.h = {}", rect.h);
        // Default surface_transform is identity.
        assert!(transform.is_identity());
        // Auto-clip applies regardless of `.clip()`.
        let s = scissor.expect("surface op carries a scissor");
        assert!((s.w - 200.0).abs() < 1e-3, "scissor.w = {}", s.w);
        assert_eq!(*alpha, crate::surface::SurfaceAlpha::Opaque);
    }

    #[test]
    fn chart3d_emits_scene3d_op_with_marks_and_framed_camera() {
        use crate::scene::{PointData, PointsHandle, ScenePoint, SceneSpec};
        use glam::Vec3;

        let pts = PointsHandle::new(PointData {
            points: vec![
                ScenePoint {
                    position: Vec3::splat(-1.0),
                    color: [1.0; 4],
                },
                ScenePoint {
                    position: Vec3::splat(1.0),
                    color: [1.0; 4],
                },
            ],
        });
        let mut root = crate::row([crate::chart3d(SceneSpec::new().points(pts))
            .width(Size::Fixed(200.0))
            .height(Size::Fixed(120.0))]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 400.0, 400.0));
        let ops = draw_ops(&root, &state);
        let DrawOp::Scene3D {
            rect,
            scissor,
            scene,
            ..
        } = ops
            .iter()
            .find(|op| matches!(op, DrawOp::Scene3D { .. }))
            .expect("Kind::Scene3D emits a DrawOp::Scene3D")
        else {
            unreachable!()
        };
        assert_eq!(scene.points.len(), 1);
        assert!(scene.meshes.is_empty() && scene.lines.is_empty());
        assert!((rect.w - 200.0).abs() < 1e-3, "rect.w = {}", rect.w);
        assert!((rect.h - 120.0).abs() < 1e-3, "rect.h = {}", rect.h);
        // Camera auto-framed the scene: eye offset from target, sane planes.
        assert!((scene.camera.eye - scene.camera.target).length() > 0.0);
        assert!(scene.camera.near > 0.0 && scene.camera.far > scene.camera.near);
        // Auto-clip scissor applies like any leaf.
        assert!(scissor.is_some());
    }

    #[test]
    fn surface_fit_contain_letterboxes_aspect_mismatch() {
        // 100×50 texture (2:1) into a 400×400 box with Contain →
        // dest = 400×200 centred vertically.
        let tex = stub_app_texture(100, 50);
        let mut root = crate::row([crate::tree::surface(tex)
            .surface_fit(crate::image::ImageFit::Contain)
            .width(Size::Fixed(400.0))
            .height(Size::Fixed(400.0))]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 600.0, 600.0));
        let ops = draw_ops(&root, &state);
        let DrawOp::AppTexture {
            rect, scissor, fit, ..
        } = ops
            .iter()
            .find(|op| matches!(op, DrawOp::AppTexture { .. }))
            .expect("surface emits a DrawOp::AppTexture")
        else {
            unreachable!()
        };
        assert_eq!(*fit, crate::image::ImageFit::Contain);
        assert!((rect.w - 400.0).abs() < 1e-3, "rect.w = {}", rect.w);
        assert!((rect.h - 200.0).abs() < 1e-3, "rect.h = {}", rect.h);
        // Scissor still clamps to the 400×400 content rect.
        let s = scissor.expect("surface op carries a scissor");
        assert!((s.h - 400.0).abs() < 1e-3, "scissor.h = {}", s.h);
    }

    #[test]
    fn surface_fit_cover_overflows_rect_with_scissor_clamp() {
        // 100×50 texture into a 400×400 box with Cover → dest = 800×400
        // (overflowing horizontally). Scissor clamps to 400×400.
        let tex = stub_app_texture(100, 50);
        let mut root = crate::row([crate::tree::surface(tex)
            .surface_fit(crate::image::ImageFit::Cover)
            .width(Size::Fixed(400.0))
            .height(Size::Fixed(400.0))]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 600.0, 600.0));
        let ops = draw_ops(&root, &state);
        let DrawOp::AppTexture {
            rect, scissor, fit, ..
        } = ops
            .iter()
            .find(|op| matches!(op, DrawOp::AppTexture { .. }))
            .expect("surface emits a DrawOp::AppTexture")
        else {
            unreachable!()
        };
        assert_eq!(*fit, crate::image::ImageFit::Cover);
        assert!((rect.w - 800.0).abs() < 1e-3, "rect.w = {}", rect.w);
        assert!((rect.h - 400.0).abs() < 1e-3, "rect.h = {}", rect.h);
        let s = scissor.expect("surface op carries a scissor");
        assert!((s.w - 400.0).abs() < 1e-3, "scissor.w = {}", s.w);
    }

    #[test]
    fn surface_transform_propagates_through_to_draw_op() {
        let tex = stub_app_texture(64, 32);
        let m = crate::affine::Affine2::rotate(0.5);
        let mut root = crate::row([crate::tree::surface(tex)
            .surface_transform(m)
            .width(Size::Fixed(200.0))
            .height(Size::Fixed(100.0))]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 400.0, 400.0));
        let ops = draw_ops(&root, &state);
        let DrawOp::AppTexture { transform, .. } = ops
            .iter()
            .find(|op| matches!(op, DrawOp::AppTexture { .. }))
            .expect("surface emits a DrawOp::AppTexture")
        else {
            unreachable!()
        };
        assert_eq!(*transform, m);
    }

    #[test]
    fn vector_emits_draw_op_carrying_asset() {
        use crate::vector::{PathBuilder, VectorAsset};
        let curve = PathBuilder::new()
            .move_to(0.0, 0.0)
            .cubic_to(20.0, 0.0, 0.0, 60.0, 20.0, 60.0)
            .stroke_solid(Color::srgb_u8(80, 200, 240), 2.0)
            .build();
        let asset = VectorAsset::from_paths([0.0, 0.0, 20.0, 60.0], vec![curve]);
        let expected_hash = asset.content_hash();
        let mut root = crate::row([crate::tree::vector(asset)
            .width(Size::Fixed(40.0))
            .height(Size::Fixed(120.0))]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 400.0, 400.0));
        let ops = draw_ops(&root, &state);
        let op = ops
            .iter()
            .find(|op| matches!(op, DrawOp::Vector { .. }))
            .expect("Kind::Vector emits a DrawOp::Vector");
        let DrawOp::Vector {
            rect,
            scissor,
            asset,
            render_mode,
            ..
        } = op
        else {
            unreachable!()
        };
        // Widget's resolved rect drives paint, not the asset's view box.
        assert!((rect.w - 40.0).abs() < 1e-3, "rect.w = {}", rect.w);
        assert!((rect.h - 120.0).abs() < 1e-3, "rect.h = {}", rect.h);
        // Auto-clip applies.
        let s = scissor.expect("vector op carries a scissor");
        assert!((s.w - 40.0).abs() < 1e-3, "scissor.w = {}", s.w);
        // Content hash round-trips through Arc into the op.
        assert_eq!(asset.content_hash(), expected_hash);
        assert_eq!(
            *render_mode,
            crate::vector::VectorRenderMode::Painted,
            "app vectors default to painted rendering"
        );
        // The asset's first segment is preserved (sanity-check that the
        // PathBuilder fed through correctly).
        let first_seg = asset.paths[0].segments.first().copied();
        assert_eq!(
            first_seg,
            Some(crate::vector::VectorSegment::MoveTo([0.0, 0.0]))
        );
    }

    #[test]
    fn vector_asset_colors_resolve_against_active_palette() {
        use crate::vector::{PathBuilder, VectorAsset, VectorColor};

        let path = PathBuilder::new()
            .move_to(0.0, 0.0)
            .line_to(10.0, 10.0)
            .stroke_solid(tokens::PRIMARY, 1.0)
            .build();
        let mut root =
            crate::tree::vector(VectorAsset::from_paths([0.0, 0.0, 10.0, 10.0], vec![path]));
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 100.0, 100.0));

        let ops = draw_ops_with_theme(&root, &state, &Theme::damascene_light());
        let DrawOp::Vector { asset, .. } = ops
            .iter()
            .find(|op| matches!(op, DrawOp::Vector { .. }))
            .expect("vector op")
        else {
            unreachable!()
        };
        let stroke = asset.paths[0].stroke.expect("stroke");
        assert_eq!(
            stroke.color,
            VectorColor::Solid(crate::Palette::damascene_light().primary),
            "vector token colors should resolve through the active palette"
        );
    }

    #[test]
    fn vector_mask_mode_resolves_mask_color_against_active_palette() {
        use crate::vector::{PathBuilder, VectorAsset, VectorRenderMode};

        let path = PathBuilder::new()
            .move_to(0.0, 0.0)
            .line_to(10.0, 10.0)
            .stroke_solid(Color::srgb_u8(1, 2, 3), 1.0)
            .build();
        let mut root =
            crate::tree::vector(VectorAsset::from_paths([0.0, 0.0, 10.0, 10.0], vec![path]))
                .vector_mask(tokens::PRIMARY);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 100.0, 100.0));

        let ops = draw_ops_with_theme(&root, &state, &Theme::damascene_light());
        let DrawOp::Vector { render_mode, .. } = ops
            .iter()
            .find(|op| matches!(op, DrawOp::Vector { .. }))
            .expect("vector op")
        else {
            unreachable!()
        };
        assert_eq!(
            *render_mode,
            VectorRenderMode::Mask {
                color: crate::Palette::damascene_light().primary
            }
        );
    }

    #[test]
    #[cfg(feature = "symbols")]
    fn math_exact_glyph_assets_are_normalized_before_msdf_rasterization() {
        let face = ttf_parser::Face::parse(damascene_fonts::NOTO_SANS_MATH_REGULAR, 0).unwrap();
        let glyph_id = face.glyph_index('√').expect("math radical glyph").0;
        let asset = math_glyph_vector_asset(glyph_id, Rect::new(-64.0, -3200.0, 1280.0, 4096.0))
            .expect("math glyph vector asset");

        assert!(
            asset.view_box[2].max(asset.view_box[3]) <= 24.001,
            "font-unit view box should be normalized before hitting the icon MSDF path: {:?}",
            asset.view_box
        );

        let mut atlas = crate::icons::msdf_atlas::IconMsdfAtlas::default();
        let slot = atlas
            .ensure_vector_asset(&asset)
            .expect("normalized glyph should rasterize");
        assert!(
            slot.rect.w <= 80 && slot.rect.h <= 80,
            "normalized math glyph should produce icon-sized MSDFs, got {:?}",
            slot.rect
        );
    }

    #[test]
    fn vector_asset_content_hash_is_stable_and_distinguishing() {
        use crate::vector::{PathBuilder, VectorAsset};
        let make = |sx: f32| {
            let p = PathBuilder::new()
                .move_to(0.0, 0.0)
                .line_to(sx, 1.0)
                .stroke_solid(Color::srgb_u8(0, 0, 0), 1.0)
                .build();
            VectorAsset::from_paths([0.0, 0.0, 10.0, 10.0], vec![p])
        };
        // Same inputs → same hash, across repeated builds.
        assert_eq!(make(1.0).content_hash(), make(1.0).content_hash());
        // Different geometry → different hash.
        assert_ne!(make(1.0).content_hash(), make(2.0).content_hash());
    }

    #[test]
    fn opacity_multiplies_alpha_on_quad_uniforms() {
        let mut root = button("X")
            .fill(Color::srgb_u8a(200, 100, 50, 200))
            .opacity(0.5);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 200.0, 100.0));
        let ops = draw_ops(&root, &state);
        let DrawOp::Quad { uniforms, .. } = &ops[0] else {
            panic!("expected quad op");
        };
        let UniformValue::Color(c) = uniforms.get("fill").expect("fill") else {
            panic!("fill should be a colour");
        };
        // 200 * 0.5 = 100
        assert_eq!(
            c.to_srgb_u8a()[3],
            100,
            "alpha should be halved by opacity 0.5"
        );
    }

    #[test]
    fn theme_can_route_implicit_surfaces_to_custom_shader() {
        let mut root = button("X").primary();
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 200.0, 100.0));

        let theme = Theme::default()
            .with_surface_shader("xp_surface")
            .with_surface_uniform("theme_strength", UniformValue::F32(0.75));
        let ops = draw_ops_with_theme(&root, &state, &theme);
        let DrawOp::Quad {
            shader, uniforms, ..
        } = &ops[0]
        else {
            panic!("expected themed surface quad");
        };

        assert_eq!(*shader, ShaderHandle::Custom("xp_surface"));
        assert_eq!(
            uniforms.get("theme_strength"),
            Some(&UniformValue::F32(0.75))
        );
        assert!(
            matches!(uniforms.get("fill"), Some(UniformValue::Color(_))),
            "familiar rounded-rect uniforms should stay available for manifests"
        );
        assert!(
            matches!(uniforms.get("vec_a"), Some(UniformValue::Color(_))),
            "custom surface shaders should also receive packed instance slots"
        );
        assert_eq!(
            uniforms.get("vec_c"),
            Some(&UniformValue::Vec4([
                1.0,
                tokens::RADIUS_MD,
                tokens::SHADOW_SM * 0.5,
                0.0
            ]))
        );
    }

    #[test]
    fn theme_can_route_surface_role_to_custom_shader() {
        let mut root = crate::titled_card("Panel", [crate::text("Body")])
            .surface_role(SurfaceRole::Popover)
            .key("panel");
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 240.0, 120.0));

        let theme = Theme::default()
            .with_role_shader(SurfaceRole::Popover, "popover_surface")
            .with_role_uniform(SurfaceRole::Popover, "elevation", UniformValue::F32(2.0));
        let ops = draw_ops_with_theme(&root, &state, &theme);
        let DrawOp::Quad {
            shader, uniforms, ..
        } = &ops[0]
        else {
            panic!("expected themed surface quad");
        };

        assert_eq!(*shader, ShaderHandle::Custom("popover_surface"));
        assert_eq!(uniforms.get("elevation"), Some(&UniformValue::F32(2.0)));
        assert_eq!(
            uniforms.get("surface_role"),
            Some(&UniformValue::F32(SurfaceRole::Popover.uniform_id()))
        );
        assert!(
            matches!(uniforms.get("vec_a"), Some(UniformValue::Color(_))),
            "role-routed custom shaders should receive packed rect slots"
        );
        // The card declares SHADOW_SM; the Popover role's shadow is a
        // default, not an override, so the declared tier survives.
        assert_eq!(
            uniforms.get("vec_c"),
            Some(&UniformValue::Vec4([
                1.0,
                tokens::RADIUS_LG,
                tokens::SHADOW_SM,
                0.0
            ]))
        );
    }

    #[test]
    fn translate_offsets_paint_rect_and_inherits_to_children() {
        // Parent translate of (50, 30) should land child rects at
        // child.computed + (50, 30). The button widget uses
        // `paint_overflow` for its focus ring, which grows the painted
        // rect outward — so we compare against the `inner_rect` uniform
        // (the post-translate layout rect) rather than the raw quad rect.
        let mut root = column([button("X").key("x")]).translate(50.0, 30.0);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 400.0, 200.0));
        let inner = inner_rect_quad_for(&root, &state, "x").expect("x quad inner_rect");
        let untranslated = find_computed(&root, "x").expect("x computed");

        assert!((inner.x - (untranslated.x + 50.0)).abs() < 0.5);
        assert!((inner.y - (untranslated.y + 30.0)).abs() < 0.5);
    }

    #[test]
    fn scale_scales_rect_around_center() {
        let mut root = column([button("X").key("x").scale(2.0).width(Size::Fixed(40.0))]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 200.0, 100.0));
        let pre = find_computed(&root, "x").expect("computed");
        let post = inner_rect_quad_for(&root, &state, "x").expect("painted inner_rect");

        // 2x scale around centre: w doubles, x shifts left by w/2.
        assert!((post.w - pre.w * 2.0).abs() < 0.5);
        assert!((post.h - pre.h * 2.0).abs() < 0.5);
        let pre_cx = pre.center_x();
        let post_cx = post.center_x();
        assert!(
            (pre_cx - post_cx).abs() < 0.5,
            "centre should be preserved by scale-around-centre",
        );
    }

    #[test]
    fn scale_cascades_to_descendants_around_the_scaling_nodes_center() {
        // CSS `transform: scale()` semantics: a scaled parent carries
        // its subtree. The child button's painted rect must map through
        // the parent's transform — scaled by 2 about the *parent's*
        // centre — not stay at its layout rect (the pre-subtree-scaling
        // behavior, where zoom entrances left panel children unscaled
        // mid-flight).
        let parent_w = 120.0;
        let parent_h = 80.0;
        let mut root = column([column([button("X").key("x").width(Size::Fixed(40.0))])
            .key("panel")
            .scale(2.0)
            .width(Size::Fixed(parent_w))
            .height(Size::Fixed(parent_h))]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 400.0, 300.0));
        let parent = find_computed(&root, "panel").expect("panel computed");
        let child = find_computed(&root, "x").expect("x computed");
        let painted = inner_rect_quad_for(&root, &state, "x").expect("x painted inner_rect");

        assert!((painted.w - child.w * 2.0).abs() < 0.5, "child w scales");
        assert!((painted.h - child.h * 2.0).abs() < 0.5, "child h scales");
        let (pcx, pcy) = (parent.center_x(), parent.center_y());
        let expected_x = pcx + (child.x - pcx) * 2.0;
        let expected_y = pcy + (child.y - pcy) * 2.0;
        assert!(
            (painted.x - expected_x).abs() < 0.5,
            "child x maps about the parent centre: painted={} expected={expected_x}",
            painted.x
        );
        assert!(
            (painted.y - expected_y).abs() < 0.5,
            "child y maps about the parent centre: painted={} expected={expected_y}",
            painted.y
        );
    }

    #[test]
    fn scaled_parent_scales_descendant_text_size() {
        // Glyphs inside a scaled subtree must paint at the scaled font
        // size — a zoomed panel whose text stayed at base size is the
        // artifact subtree scaling exists to prevent.
        let mut root = column([column([text("hello").key("t").font_size(14.0)])
            .key("panel")
            .scale(2.0)]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 400.0, 300.0));
        let ops = draw_ops(&root, &state);
        let size = ops
            .iter()
            .find_map(|op| match op {
                DrawOp::GlyphRun { id, size, .. } if id.contains("[t]") => Some(*size),
                _ => None,
            })
            .expect("glyph run for t");
        assert!(
            (size - 28.0).abs() < 0.01,
            "14px text under a 2x parent paints at 28px, got {size}"
        );
    }

    #[test]
    fn shadow_auto_expands_painted_rect_around_inner_rect() {
        // `.shadow(s)` should auto-widen the painted quad without the
        // widget needing to set `paint_overflow` — the shader needs the
        // halo room to draw the soft band outside the layout rect.
        // No surface_role here so the El's shadow value reaches the
        // shader unchanged and we can assert the exact halo geometry.
        let mut root = column([El::new(Kind::Group)
            .key("c")
            .fill(tokens::CARD)
            .radius(tokens::RADIUS_LG)
            .shadow(tokens::SHADOW_MD)
            .width(Size::Fixed(80.0))
            .height(Size::Fixed(40.0))]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 200.0, 200.0));
        let ops = draw_ops(&root, &state);
        let (painted, inner) = ops
            .iter()
            .find_map(|op| match op {
                DrawOp::Quad {
                    id, rect, uniforms, ..
                } if id.contains("c") => {
                    let UniformValue::Vec4(v) = uniforms.get("inner_rect")? else {
                        return None;
                    };
                    Some((*rect, Rect::new(v[0], v[1], v[2], v[3])))
                }
                _ => None,
            })
            .expect("shadowed quad with inner_rect");

        // SHADOW_MD expands via `shadow_extents`: layer 1 (dy 4,
        // blur 6, spread −1) dominates → sides 5, top 1, bottom 9.
        let (sides, top, bottom) = crate::paint::shadow::shadow_extents(tokens::SHADOW_MD);
        assert_eq!((sides, top, bottom), (5.0, 1.0, 9.0));
        assert!(
            (inner.x - painted.x - sides).abs() < 0.5,
            "left halo == recipe sides, painted.x={}, inner.x={}",
            painted.x,
            inner.x,
        );
        assert!(
            (painted.right() - inner.right() - sides).abs() < 0.5,
            "right halo == recipe sides",
        );
        assert!(
            (inner.y - painted.y - top).abs() < 0.5,
            "top halo == recipe top",
        );
        assert!(
            (painted.bottom() - inner.bottom() - bottom).abs() < 0.5,
            "bottom halo == recipe bottom",
        );
    }

    #[test]
    fn shadow_overflow_takes_per_side_max_with_explicit_paint_overflow() {
        // A focus-style outset of 8 on every side combined with
        // SHADOW_MD (recipe extents: sides 5, top 1, bottom 9) should
        // resolve to l=8, r=8, t=8, b=9 — the shadow only wins where
        // its reach exceeds the explicit paint_overflow (bottom).
        let combined =
            super::combined_overflow(crate::tree::Sides::all(8.0), tokens::SHADOW_MD, 0.0, 0.0);
        assert!((combined.left - 8.0).abs() < f32::EPSILON);
        assert!((combined.right - 8.0).abs() < f32::EPSILON);
        assert!((combined.top - 8.0).abs() < f32::EPSILON);
        assert!((combined.bottom - 9.0).abs() < f32::EPSILON);
    }

    #[test]
    fn panel_and_popover_strokes_are_defaults_not_overrides() {
        use crate::theme::Theme;
        use crate::widgets::alert::alert;
        use crate::widgets::card::card;
        use crate::widgets::popover::popover_panel;

        let theme = Theme::default();
        let quad = |root: El, id_frag: &str| {
            let mut root = column([root]);
            let mut state = UiState::new();
            crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 400.0, 200.0));
            draw_ops_with_theme(&root, &state, &theme)
                .into_iter()
                .find_map(|op| match op {
                    DrawOp::Quad { id, uniforms, .. } if id.contains(id_frag) => Some(uniforms),
                    _ => None,
                })
                .expect("the surface's quad")
        };
        let stroke = |uniforms: &UniformBlock| match uniforms.get("stroke") {
            Some(UniformValue::Color(c)) => *c,
            other => panic!("no stroke colour: {other:?}"),
        };
        let width = |uniforms: &UniformBlock| match uniforms.get("stroke_width") {
            Some(UniformValue::F32(w)) => *w,
            other => panic!("no stroke width: {other:?}"),
        };
        let body = || crate::widgets::text::text("body");

        // The stock frames: a panel in BORDER, a floating surface in
        // INPUT, both one pixel.
        let stock = quad(card([body()]), "card");
        assert_eq!(stroke(&stock), theme.resolve(tokens::BORDER));
        assert_eq!(width(&stock), 1.0);
        let floating = quad(popover_panel([body()]), "popover_panel");
        assert_eq!(stroke(&floating), theme.resolve(tokens::INPUT));

        // Through 0.8 the roles wrote their stroke over the node's, so
        // none of these three had any effect.
        let highlighted = quad(card([body()]).stroke(tokens::PRIMARY), "card");
        assert_eq!(stroke(&highlighted), theme.resolve(tokens::PRIMARY));
        let borderless = quad(card([body()]).stroke_width(0.0), "card");
        assert_eq!(width(&borderless), 0.0);
        let tinted = quad(alert([body()]).destructive(), "alert");
        assert_eq!(
            stroke(&tinted).token,
            Some("destructive"),
            "a status-tinted alert keeps the border its tint gave it"
        );

        // A panel that declared no stroke is still framed by the role.
        let bare = quad(
            El::new(Kind::Group)
                .key("bare")
                .fill(tokens::CARD)
                .surface_role(SurfaceRole::Panel)
                .child(body()),
            "bare",
        );
        assert_eq!(stroke(&bare), theme.resolve(tokens::BORDER));
        assert_eq!(width(&bare), 1.0);
    }

    #[test]
    fn input_role_paint_is_default_not_override() {
        use crate::selection::Selection;
        use crate::theme::Theme;
        use crate::widgets::text_input::text_input;

        let theme = Theme::default();
        let quad_color_in = |theme: &Theme, root: &El, id_frag: &str, key: &'static str| {
            let mut root = root.clone();
            let mut state = UiState::new();
            crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 400.0, 100.0));
            draw_ops_with_theme(&root, &state, theme)
                .iter()
                .find_map(|op| match op {
                    DrawOp::Quad { id, uniforms, .. } if id.contains(id_frag) => {
                        Some(uniforms.get(key).and_then(|v| match v {
                            UniformValue::Color(c) => Some(*c),
                            _ => None,
                        }))
                    }
                    _ => None,
                })
                .expect("quad for the input el")
        };
        let quad_color =
            |root: &El, id_frag: &str, key: &'static str| quad_color_in(&theme, root, id_frag, key);
        let rgb = |c: Color| (c.to_srgb_u8a()[0], c.to_srgb_u8a()[1], c.to_srgb_u8a()[2]);

        // Stock input: the role provides the derived trough fill.
        let sel = Selection::default();
        let stock = column([text_input("field", "v", &sel)]);
        let derived = theme.resolve(tokens::MUTED).darken(0.08);
        assert_eq!(
            rgb(quad_color(&stock, "field", "fill").expect("role default fill")),
            rgb(derived),
            "stock input trough should be the role's derived muted.darken(0.08)"
        );
        // Under a light palette the trough is `muted` itself: darkened,
        // it sat below its own border and under every text token's
        // 4.5:1.
        let light = Theme::damascene_light();
        assert_eq!(
            rgb(quad_color_in(&light, &stock, "field", "fill").expect("role default fill")),
            (244, 244, 245),
            "a light palette's stock input trough is `muted`"
        );

        // Authored paint wins over the role material — through 0.6 the
        // role applied with set_ and silently discarded these.
        let authored = column([text_input("field", "v", &sel)
            .fill(tokens::PRIMARY)
            .stroke(tokens::RING)]);
        assert_eq!(
            rgb(quad_color(&authored, "field", "fill").expect("authored fill")),
            rgb(theme.resolve(tokens::PRIMARY)),
            "authored .fill() must survive the Input role"
        );
        assert_eq!(
            rgb(quad_color(&authored, "field", "stroke").expect("authored stroke")),
            rgb(theme.resolve(tokens::RING)),
            "authored .stroke() must survive the Input role"
        );
    }

    /// The quad of the node keyed `k`, with that node's hover envelope
    /// pinned at `hover`.
    fn hovered_quad(el: El, hover: f32) -> Option<UniformBlock> {
        quad_in_state(el, crate::state::EnvelopeKind::Hover, hover)
    }

    /// The quad of the lone node `el`, with its `kind` envelope pinned
    /// at `amount`.
    fn quad_in_state(
        el: El,
        kind: crate::state::EnvelopeKind,
        amount: f32,
    ) -> Option<UniformBlock> {
        use crate::theme::Theme;

        let mut root = column([el]).padding(20.0);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 300.0, 200.0));
        let id = root.children[0].computed_id.clone();
        state.animation.set_envelope(&id, kind, amount);
        draw_ops_with_theme(&root, &state, &Theme::default())
            .into_iter()
            .find_map(|op| match op {
                DrawOp::Quad {
                    id: quad, uniforms, ..
                } if quad == id => Some(uniforms),
                _ => None,
            })
    }

    fn fill_of(uniforms: &UniformBlock) -> Color {
        match uniforms.get("fill") {
            Some(UniformValue::Color(c)) => *c,
            other => panic!("expected a fill colour, got {other:?}"),
        }
    }

    #[test]
    fn hover_leaves_a_role_provided_fill_alone() {
        // An input authors no fill: its `Input` role paints the
        // trough. The hover path used to read that as "unfilled" and
        // synthesise an accent fill at the hover amount, which
        // replaced the trough — transparent at the start of every
        // hover, accent at the end.
        use crate::selection::Selection;
        use crate::widgets::text_input::text_input;

        let selection = Selection::default();
        let field = || text_input("k", "v", &selection);
        let rest = fill_of(&hovered_quad(field(), 0.0).expect("trough quad"));
        assert_eq!(rest.a, 1.0, "the trough is opaque at rest");
        for hover in [0.1, 1.0] {
            let hovered = fill_of(&hovered_quad(field(), hover).expect("trough quad"));
            assert_eq!(hovered, rest, "hover {hover}");
        }
    }

    #[test]
    fn a_disabled_node_shows_no_hover() {
        // It stays the hover target for its cursor; it must not fade
        // an accent fill in under the pointer.
        let ghost = || crate::button("Go").key("k").ghost().disabled();
        assert!(
            hovered_quad(ghost(), 1.0).is_none_or(|u| !u.contains_key("fill")),
            "a disabled ghost button grows no hover fill"
        );
        let filled = || crate::button("Go").key("k").primary().disabled();
        let rest = fill_of(&hovered_quad(filled(), 0.0).expect("quad"));
        let hovered = fill_of(&hovered_quad(filled(), 1.0).expect("quad"));
        assert_eq!(hovered, rest);
        // Enabled, the same ghost button does answer.
        let live = crate::button("Go").key("k").ghost();
        assert!(hovered_quad(live, 1.0).is_some_and(|u| u.contains_key("fill")));
    }

    #[test]
    fn opacity_reaches_images_links_and_vector_masks() {
        // Paint with no colour of its own to carry the fade: an
        // untinted image, a link (recoloured after the fade was
        // applied), a one-colour vector mask.
        use crate::image::Image;
        use crate::vector::{PathBuilder, VectorAsset, VectorRenderMode};

        let pixels = Image::from_rgba8(1, 1, vec![255, 0, 0, 255]);
        let asset = VectorAsset::from_paths(
            [0.0, 0.0, 10.0, 10.0],
            vec![
                PathBuilder::new()
                    .move_to(0.0, 0.0)
                    .line_to(10.0, 10.0)
                    .stroke_solid(tokens::FOREGROUND, 1.0)
                    .build(),
            ],
        );
        let tree = |opacity: f32| {
            column([
                crate::tree::image(pixels.clone()).key("img"),
                crate::text("standalone").link("https://example.com"),
                crate::text_runs([crate::text("plain "), crate::text("inline").link("u")]),
                crate::vector(asset.clone())
                    .vector_mask(tokens::PRIMARY)
                    .width(Size::Fixed(10.0))
                    .height(Size::Fixed(10.0)),
            ])
            .opacity(opacity)
        };
        let alphas = |opacity: f32| {
            let mut root = tree(opacity);
            let mut state = UiState::new();
            crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 300.0, 300.0));
            let mut out = Vec::new();
            for op in draw_ops(&root, &state) {
                match op {
                    DrawOp::Image { tint, .. } => out.push(("image", tint.map_or(1.0, |c| c.a))),
                    DrawOp::GlyphRun { color, link, .. } => {
                        assert!(link.is_some());
                        assert_eq!(color.token, tokens::LINK_FOREGROUND.token);
                        out.push(("link", color.a));
                    }
                    DrawOp::AttributedText { runs, .. } => {
                        for (text, style) in runs {
                            out.push((
                                if text == "inline" { "run-link" } else { "run" },
                                style.color.a,
                            ));
                        }
                    }
                    DrawOp::Vector { render_mode, .. } => match render_mode {
                        VectorRenderMode::Mask { color } => out.push(("mask", color.a)),
                        VectorRenderMode::Painted => panic!("expected a mask"),
                    },
                    _ => {}
                }
            }
            out
        };
        let names = ["image", "link", "run", "run-link", "mask"];
        let full = alphas(1.0);
        let half = alphas(0.5);
        assert_eq!(full.iter().map(|(n, _)| *n).collect::<Vec<_>>(), names);
        for ((name, full), (_, half)) in full.iter().zip(&half) {
            assert!(*full > 0.0, "{name}");
            assert!((half - full * 0.5).abs() < 1e-6, "{name}: {half} vs {full}");
        }
    }

    #[test]
    fn opacity_rides_on_the_ops_with_no_colour_to_carry_it() {
        // A painted vector, an icon in its own colours, an app texture,
        // a 3D scene and a plot's data layer keep their paint where no
        // op colour reaches. The op carries the node's opacity so the
        // backend can apply it.
        use crate::plot::{Lane, PlotSpec, Sample, SeriesHandle};
        use crate::scene::SceneSpec;
        use crate::vector::{PathBuilder, VectorAsset};

        let asset = VectorAsset::from_paths(
            [0.0, 0.0, 10.0, 10.0],
            vec![
                PathBuilder::new()
                    .move_to(0.0, 0.0)
                    .line_to(10.0, 10.0)
                    .stroke_solid(tokens::FOREGROUND, 1.0)
                    .build(),
            ],
        );
        let series = SeriesHandle::new(vec![Sample::new(0.0, 0.0), Sample::new(1.0, 1.0)]);
        let logo = crate::SvgIcon::parse(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
                <rect width="24" height="24" fill="#ffb000"/></svg>"##,
        )
        .expect("icon svg");
        let tex = stub_app_texture(16, 16);
        let boxed = |el: El| el.width(Size::Fixed(40.0)).height(Size::Fixed(40.0));
        let tree = |opacity: f32| {
            column([
                boxed(crate::vector(asset.clone())),
                crate::icon(logo.clone()),
                boxed(crate::tree::surface(tex.clone())),
                boxed(crate::tree::chart3d(SceneSpec::new())),
                crate::tree::plot(PlotSpec::new().line(&series))
                    .key("p")
                    .width(Size::Fixed(240.0))
                    .height(Size::Fixed(160.0)),
                crate::tree::plot(PlotSpec::new().lane(Lane::digital("ch0", &series)))
                    .key("lanes")
                    .width(Size::Fixed(240.0))
                    .height(Size::Fixed(160.0)),
            ])
            .opacity(opacity)
        };
        let opacities = |opacity: f32| {
            let mut root = tree(opacity);
            let mut state = UiState::new();
            crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 300.0, 700.0));
            state.prepare_plots(&root);
            let mut out = Vec::new();
            for op in draw_ops(&root, &state) {
                match op {
                    DrawOp::Vector { opacity, .. } => out.push(("vector", opacity)),
                    DrawOp::Icon { opacity, .. } => out.push(("icon", opacity)),
                    DrawOp::AppTexture { opacity, .. } => out.push(("texture", opacity)),
                    DrawOp::Scene3D { opacity, .. } => out.push(("scene", opacity)),
                    _ => {}
                }
            }
            out
        };
        // The last three scenes: `chart3d`, a plot's data layer, and
        // a lane plot's.
        let names = ["vector", "icon", "texture", "scene", "scene", "scene"];
        for want in [1.0, 0.5] {
            let got = opacities(want);
            assert_eq!(got.iter().map(|(n, _)| *n).collect::<Vec<_>>(), names);
            for (name, opacity) in got {
                assert_eq!(opacity, want, "{name}");
            }
        }
    }

    #[test]
    fn a_math_glyph_fades_in_its_colour_and_not_again_on_the_op() {
        // A stretched math glyph (here the radical sign) is a vector
        // whose one colour is final, like a text glyph's. An op
        // opacity on top would fade it twice.
        use crate::vector::VectorRenderMode;
        let glyphs = |opacity: f32| {
            let expr = crate::math::parse_tex(r"\sqrt{x}").expect("valid tex");
            let mut root = crate::math_block(expr).opacity(opacity);
            let mut state = UiState::new();
            crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 300.0, 120.0));
            draw_ops(&root, &state)
                .into_iter()
                .filter_map(|op| match op {
                    DrawOp::Vector {
                        id,
                        render_mode,
                        opacity,
                        ..
                    } if id.contains(".math-glyph-id.") => {
                        let VectorRenderMode::Mask { color } = render_mode else {
                            panic!("a math glyph is a one-colour mask");
                        };
                        Some((color.a, opacity))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let full = glyphs(1.0);
        let half = glyphs(0.5);
        assert_eq!(full.len(), 1, "one radical sign");
        assert_eq!(half.len(), 1);
        assert!(
            (half[0].0 - full[0].0 * 0.5).abs() < 1e-6,
            "{half:?} vs {full:?}"
        );
        assert_eq!((full[0].1, half[0].1), (1.0, 1.0));
    }

    #[test]
    fn a_ghost_button_borrows_no_frame_from_its_role() {
        // `button()` is a `Raised` surface and `.ghost()` clears its
        // paint, so its quad exists only to carry the focus ring or
        // the hover wash. The role used to frame that quad anyway: a
        // border and a shadow appearing on keyboard focus, and at full
        // strength on the first frame of a hover.
        use crate::state::EnvelopeKind;

        let ghost = || crate::button("Go").key("k").ghost();
        let focused = quad_in_state(ghost(), EnvelopeKind::FocusRing, 1.0).expect("ring quad");
        assert!(focused.contains_key("focus_color"), "the ring is painted");
        let hovered = hovered_quad(ghost(), 0.3).expect("hover quad");
        assert!(hovered.contains_key("fill"), "the hover wash is painted");
        for (state, quad) in [("focused", &focused), ("hovered", &hovered)] {
            assert!(!quad.contains_key("stroke"), "{state}: {quad:?}");
            assert!(!quad.contains_key("shadow"), "{state}: {quad:?}");
        }
        // A button that paints a surface keeps its role's frame.
        let outline = hovered_quad(crate::button("Go").key("k").outline(), 0.0).expect("quad");
        assert_eq!(
            outline.get("shadow"),
            Some(&UniformValue::F32(tokens::SHADOW_XS))
        );
    }

    #[test]
    fn an_authored_flat_shadow_and_stroke_width_beat_the_role() {
        // `.shadow(0.0)` wrote no uniform, so the role filled its own
        // tier back in; `.stroke_width(..)` was written only beside an
        // authored colour, so it could not size the role's border.
        use crate::selection::Selection;
        use crate::widgets::text_input::text_input;

        let f32_of = |uniforms: &UniformBlock, key: &str| match uniforms.get(key) {
            Some(UniformValue::F32(v)) => Some(*v),
            _ => None,
        };
        let body = || crate::text("body");
        let stock = hovered_quad(crate::card([body()]), 0.0).expect("card");
        assert_eq!(f32_of(&stock, "shadow"), Some(tokens::SHADOW_SM));
        let flat = hovered_quad(crate::card([body()]).shadow(0.0), 0.0).expect("card");
        assert_eq!(f32_of(&flat, "shadow"), Some(0.0));
        let flat_button = hovered_quad(crate::button("Go").shadow(0.0), 0.0).expect("button");
        assert_eq!(f32_of(&flat_button, "shadow"), Some(0.0));

        let selection = Selection::default();
        let field = || text_input("k", "v", &selection);
        let stock = hovered_quad(field(), 0.0).expect("input");
        assert_eq!(f32_of(&stock, "stroke_width"), Some(1.0));
        for width in [0.0, 2.0] {
            let sized = hovered_quad(field().stroke_width(width), 0.0).expect("input");
            assert_eq!(f32_of(&sized, "stroke_width"), Some(width));
            assert!(sized.contains_key("stroke"), "the role still colours it");
        }
        let panel = El::new(Kind::Group)
            .fill(tokens::CARD)
            .surface_role(SurfaceRole::Panel)
            .stroke_width(2.0)
            .child(body());
        let panel = hovered_quad(panel, 0.0).expect("panel");
        assert_eq!(f32_of(&panel, "stroke_width"), Some(2.0));
    }

    #[test]
    fn a_disabled_control_in_a_disabled_container_fades_once() {
        // Disabled is a state, not a stack of fades. Opacity cascades
        // by multiplying, so a disabled button in a disabled row was
        // drawn at a quarter strength beside its half-strength
        // neighbour.
        let alphas = |root: El| {
            let mut root = root;
            let mut state = UiState::new();
            crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 300.0, 100.0));
            let ops = draw_ops(&root, &state);
            let fill_alpha = |frag: &str| {
                ops.iter()
                    .find_map(|op| match op {
                        DrawOp::Quad { id, uniforms, .. } if id.contains(frag) => {
                            Some(fill_of(uniforms).a)
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("no quad for {frag}"))
            };
            (fill_alpha("[a]"), fill_alpha("[b]"))
        };
        let a = || crate::button("A").key("a");
        let b = || crate::button("B").key("b");
        let half = tokens::DISABLED_ALPHA;

        assert_eq!(alphas(row([a().disabled(), b()]).disabled()), (half, half));
        // Through a container that is not itself disabled.
        assert_eq!(
            alphas(row([column([a().disabled()]), b()]).disabled()),
            (half, half)
        );
        // An authored opacity is not a disabled fade: it still
        // multiplies, on either side of the disabled pair.
        assert_eq!(
            alphas(row([a().disabled(), b()]).disabled().opacity(0.5)),
            (half, half),
            "`.opacity()` after `.disabled()` replaces the fade on that node"
        );
        assert_eq!(
            alphas(column([row([a().disabled(), b()]).disabled()]).opacity(0.5)),
            (half * 0.5, half * 0.5)
        );
        // A node already below the disabled strength stays there, and
        // takes its disabled children no lower.
        assert_eq!(
            alphas(row([a().disabled(), b()]).opacity(0.2).disabled()),
            (0.2, 0.2)
        );
        // Nothing changes for the unnested cases.
        assert_eq!(alphas(row([a().disabled(), b()])), (half, 1.0));
        assert_eq!(alphas(row([a(), b()]).disabled()), (half, half));
    }

    #[test]
    fn a_faded_surface_tells_its_shader_the_opacity() {
        // The drop shadow has no colour uniform to carry the fade, so
        // the quad carries the opacity itself — at any depth, and
        // only when there is a fade to report.
        let quad_opacity = |outer: f32, inner: f32| {
            let mut root = column([column([El::new(Kind::Group)
                .key("s")
                .fill(tokens::CARD)
                .shadow(tokens::SHADOW_MD)
                .opacity(inner)
                .width(Size::Fixed(40.0))
                .height(Size::Fixed(40.0))])
            .opacity(outer)]);
            let mut state = UiState::new();
            crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 100.0, 100.0));
            draw_ops(&root, &state)
                .iter()
                .find_map(|op| match op {
                    DrawOp::Quad { id, uniforms, .. } if id.contains("s") => {
                        Some(uniforms.get("opacity").copied())
                    }
                    _ => None,
                })
                .expect("quad for the surface")
        };
        assert_eq!(quad_opacity(1.0, 1.0), None);
        assert_eq!(quad_opacity(1.0, 0.5), Some(UniformValue::F32(0.5)));
        assert_eq!(quad_opacity(0.5, 0.5), Some(UniformValue::F32(0.25)));
    }

    #[test]
    fn opacity_fades_role_provided_fill_and_stroke() {
        // An Input-role trough authors no fill or stroke: the theme
        // supplies both at paint time. They must meet the node's
        // opacity like authored paint does, or a faded (disabled)
        // input keeps a full-strength box around faded text.
        use crate::theme::Theme;

        let trough = |opacity: f32| {
            let mut root = column([El::new(Kind::Group)
                .key("s")
                .surface_role(SurfaceRole::Input)
                .opacity(opacity)
                .width(Size::Fixed(40.0))
                .height(Size::Fixed(40.0))]);
            let mut state = UiState::new();
            crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 100.0, 100.0));
            let alpha_of = |uniforms: &UniformBlock, key: &str| match uniforms.get(key) {
                Some(UniformValue::Color(c)) => c.a,
                other => panic!("{key}: expected a colour, got {other:?}"),
            };
            draw_ops_with_theme(&root, &state, &Theme::default())
                .iter()
                .find_map(|op| match op {
                    DrawOp::Quad { id, uniforms, .. } if id.contains("s") => {
                        Some((alpha_of(uniforms, "fill"), alpha_of(uniforms, "stroke")))
                    }
                    _ => None,
                })
                .expect("quad for the trough")
        };

        let (fill, stroke) = trough(1.0);
        let (faded_fill, faded_stroke) = trough(0.5);
        assert!(fill > 0.0 && stroke > 0.0);
        assert!(
            (faded_fill - fill * 0.5).abs() < 1e-6,
            "{faded_fill} vs {fill}"
        );
        assert!(
            (faded_stroke - stroke * 0.5).abs() < 1e-6,
            "{faded_stroke} vs {stroke}"
        );
    }

    #[test]
    fn shadow_scale_reaches_role_defaults_and_keeps_the_restore_path() {
        use crate::theme::Theme;

        let panel = |key: &str| {
            El::new(Kind::Group)
                .key(key)
                .fill(tokens::CARD)
                .surface_role(SurfaceRole::Panel)
                .width(Size::Fixed(40.0))
                .height(Size::Fixed(40.0))
        };
        let quad_shadow = |root: &El, state: &UiState, theme: &Theme| {
            draw_ops_with_theme(root, state, theme)
                .iter()
                .find_map(|op| match op {
                    DrawOp::Quad { id, uniforms, .. } if id.contains("s") => {
                        Some(uniforms.get("shadow").and_then(|v| match v {
                            UniformValue::F32(f) => Some(*f),
                            _ => None,
                        }))
                    }
                    _ => None,
                })
                .expect("quad for the surfaced el")
        };

        // A Panel surface with no declared tier: the role default
        // scales with the theme's shadow scale.
        let mut root = column([panel("s")]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 100.0, 100.0));
        let half = Theme::default().with_shadow_scale(0.5);
        assert_eq!(
            quad_shadow(&root, &state, &half),
            Some(tokens::SHADOW_SM * 0.5)
        );

        // At 0.0 the scaled-away default is OMITTED, not written as
        // zero — that absence is the restore path...
        let flat = Theme::default().with_shadow_scale(0.0);
        assert_eq!(quad_shadow(&root, &state, &flat), None);

        // ...which a role-uniform re-elevation can fill: flat app,
        // shadowed Panel role.
        let restored = Theme::default().with_shadow_scale(0.0).with_role_uniform(
            SurfaceRole::Panel,
            "shadow",
            UniformValue::F32(tokens::SHADOW_MD),
        );
        assert_eq!(
            quad_shadow(&root, &state, &restored),
            Some(tokens::SHADOW_MD)
        );

        // End-to-end resurrect regression: a stock card's recipe
        // shadow is flattened by the metrics pass, and the Panel role
        // default must NOT fill it back in at paint time.
        let mut card_root = column([crate::card([crate::text("Body")]).key("s")]);
        flat.apply_metrics(&mut card_root);
        let mut card_state = UiState::new();
        crate::layout::layout(
            &mut card_root,
            &mut card_state,
            Rect::new(0.0, 0.0, 100.0, 100.0),
        );
        assert_eq!(quad_shadow(&card_root, &card_state, &flat), None);
    }

    #[test]
    fn surface_roles_default_shadow_tiers_without_clobbering() {
        // shadcn elevation mapping: Panel (cards) defaults shadow-sm,
        // Popover (menus/tooltips) defaults shadow-md, and a widget's
        // *declared* shadow always wins — dialogs share the Popover
        // role but declare SHADOW_LG and must keep it (pre-0.4.7 the
        // role overrode it, rendering popovers at the dialog tier).
        let cases = [
            (SurfaceRole::Panel, None, tokens::SHADOW_SM),
            (SurfaceRole::Raised, None, tokens::SHADOW_XS),
            (SurfaceRole::Popover, None, tokens::SHADOW_MD),
            (
                SurfaceRole::Popover,
                Some(tokens::SHADOW_LG),
                tokens::SHADOW_LG,
            ),
            (
                SurfaceRole::Panel,
                Some(tokens::SHADOW_MD),
                tokens::SHADOW_MD,
            ),
        ];
        for (role, declared, expected) in cases {
            let mut el = El::new(Kind::Group)
                .key("s")
                .fill(tokens::CARD)
                .surface_role(role)
                .width(Size::Fixed(40.0))
                .height(Size::Fixed(40.0));
            if let Some(s) = declared {
                el = el.shadow(s);
            }
            let mut root = column([el]);
            let mut state = UiState::new();
            crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 100.0, 100.0));
            let ops = draw_ops(&root, &state);
            let shadow = ops
                .iter()
                .find_map(|op| match op {
                    DrawOp::Quad { id, uniforms, .. } if id.contains("s") => {
                        match uniforms.get("shadow") {
                            Some(UniformValue::F32(v)) => Some(*v),
                            _ => Some(0.0),
                        }
                    }
                    _ => None,
                })
                .expect("quad for the shadowed el");
            assert_eq!(
                shadow, expected,
                "role {role:?} declared {declared:?} must render level {expected}"
            );
        }
    }

    #[test]
    fn shadow_overflow_is_zero_when_shadow_is_zero() {
        let combined = super::combined_overflow(crate::tree::Sides::zero(), 0.0, 0.0, 0.0);
        assert_eq!(combined, crate::tree::Sides::zero());
    }

    #[test]
    fn focus_overflow_outsets_painted_rect_by_ring_width() {
        let combined =
            super::combined_overflow(crate::tree::Sides::zero(), 0.0, 0.0, tokens::RING_WIDTH);
        assert_eq!(combined, crate::tree::Sides::all(tokens::RING_WIDTH));
    }

    #[test]
    fn inside_focus_ring_does_not_outset_painted_rect() {
        use crate::layout::layout;

        let mut tree = column([crate::menu_item("Open")
            .key("item")
            .width(Size::Fixed(100.0))])
        .padding(20.0);
        let mut state = UiState::new();
        layout(&mut tree, &mut state, Rect::new(0.0, 0.0, 200.0, 100.0));
        let target = state.target_of_key(&tree, "item").expect("item target");
        state.focused = Some(target);
        state.focus_visible = true;
        state.apply_to_state();
        state.set_animation_mode(crate::state::AnimationMode::Settled);
        state.tick_visual_animations(&mut tree, web_time::Instant::now(), &Palette::default());

        let item_rect = state.rect_of_key("item").expect("item rect");
        let ops = draw_ops(&tree, &state);
        let DrawOp::Quad { rect, uniforms, .. } =
            find_quad(&ops, "menu_item[item]").expect("menu item quad")
        else {
            panic!("expected menu item quad");
        };
        assert_eq!(*rect, item_rect);
        assert_eq!(
            uniforms.get("focus_width"),
            Some(&UniformValue::F32(-tokens::RING_WIDTH))
        );
    }

    #[test]
    fn stroke_overflow_outsets_painted_rect_by_half_width_plus_aa_tail() {
        // Stroke straddles the boundary; without any outset, cardinal
        // pixels of curved boundaries (radio indicator, switch thumb)
        // get clipped because the outside half of the band falls
        // outside the layout rect. Auto-widen by stroke_width/2 + 1px
        // (AA tail) so the full band rasterises symmetrically.
        let combined = super::combined_overflow(crate::tree::Sides::zero(), 0.0, 1.0, 0.0);
        let halo = 1.0 * 0.5 + 1.0;
        assert!((combined.left - halo).abs() < f32::EPSILON);
        assert!((combined.right - halo).abs() < f32::EPSILON);
        assert!((combined.top - halo).abs() < f32::EPSILON);
        assert!((combined.bottom - halo).abs() < f32::EPSILON);
    }

    #[test]
    fn stroke_and_shadow_take_per_side_max() {
        // Shadow's bottom halo (blur*1.5 = 18) beats stroke (1.5) on
        // the bottom; stroke beats shadow on the top (blur*0.5 = 6 vs
        // 1.5? no — shadow wins there too). Use a small shadow so the
        // stroke halo wins on the top.
        let combined = super::combined_overflow(crate::tree::Sides::zero(), 1.0, 4.0, 0.0);
        // Stroke halo = 4*0.5 + 1 = 3. Shadow blur = 1 → top = 0.5,
        // bottom = 1.5, l/r = 1. Stroke wins on every side.
        assert!(
            (combined.top - 3.0).abs() < f32::EPSILON,
            "top = {}",
            combined.top
        );
        assert!((combined.left - 3.0).abs() < f32::EPSILON);
        assert!((combined.right - 3.0).abs() < f32::EPSILON);
        // Bottom: max(stroke=3, shadow*1.5=1.5) → stroke wins.
        assert!((combined.bottom - 3.0).abs() < f32::EPSILON);
    }

    #[test]
    fn stroked_indicator_painted_rect_outsets_layout_rect() {
        // Regression for the radio indicator: a small stroked circle
        // looked flattened at the cardinal directions because its
        // painted quad equalled the 16×16 layout rect, clipping the
        // outside half of the stroke band on the top/bottom/left/right.
        // After the fix, the quad outsets by stroke_width/2 + 1 on each
        // side so the AA tail rasterises cleanly.
        let mut root = column([El::new(Kind::Custom("radio-indicator"))
            .key("indicator")
            .width(Size::Fixed(16.0))
            .height(Size::Fixed(16.0))
            .radius(tokens::RADIUS_PILL)
            .fill(tokens::CARD)
            .stroke(tokens::INPUT)]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 100.0, 100.0));

        let ops = draw_ops(&root, &state);
        let (painted, inner) = ops
            .iter()
            .find_map(|op| match op {
                DrawOp::Quad {
                    id, rect, uniforms, ..
                } if id.contains("indicator") => {
                    let UniformValue::Vec4(v) = uniforms.get("inner_rect")? else {
                        return None;
                    };
                    Some((*rect, Rect::new(v[0], v[1], v[2], v[3])))
                }
                _ => None,
            })
            .expect("stroked indicator quad with inner_rect");

        // stroke_width default = 1 → halo = 0.5 + 1 = 1.5 on each side.
        let halo = 1.5;
        assert!(
            (inner.x - painted.x - halo).abs() < 1e-3,
            "left halo, painted.x={}, inner.x={}",
            painted.x,
            inner.x,
        );
        assert!(
            (painted.right() - inner.right() - halo).abs() < 1e-3,
            "right halo",
        );
        assert!((inner.y - painted.y - halo).abs() < 1e-3, "top halo",);
        assert!(
            (painted.bottom() - inner.bottom() - halo).abs() < 1e-3,
            "bottom halo",
        );
        // Layout rect itself is unchanged — only the painted quad
        // grows; the SDF still anchors to the original 16×16 box.
        assert!((inner.w - 16.0).abs() < 1e-3);
        assert!((inner.h - 16.0).abs() < 1e-3);
    }

    #[test]
    fn shadow_uniform_is_set_when_n_shadow_is_nonzero() {
        let mut root = column([El::new(Kind::Group)
            .key("c")
            .fill(tokens::CARD)
            .radius(tokens::RADIUS_LG)
            .shadow(tokens::SHADOW_MD)
            .width(Size::Fixed(80.0))
            .height(Size::Fixed(40.0))]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 200.0, 200.0));
        let ops = draw_ops(&root, &state);
        let uniforms = ops
            .iter()
            .find_map(|op| match op {
                DrawOp::Quad { id, uniforms, .. } if id.contains("c") => Some(uniforms.clone()),
                _ => None,
            })
            .expect("shadowed quad");
        assert_eq!(
            uniforms.get("shadow"),
            Some(&UniformValue::F32(tokens::SHADOW_MD)),
            ".shadow(SHADOW_MD) on a node without surface_role must reach the shader unchanged",
        );
    }

    #[test]
    fn theme_role_override_propagates_to_painted_rect() {
        // The card widget declares SHADOW_SM and binds
        // SurfaceRole::Panel (whose default is the same tier). The
        // painted rect must track the *effective* post-theme shadow's
        // recipe extents — over-expanding wastes overdraw budget.
        let mut root = column([crate::titled_card("Card", [crate::text("Body")]).key("c")]);
        let mut state = UiState::new();
        crate::layout::layout(&mut root, &mut state, Rect::new(0.0, 0.0, 200.0, 200.0));
        let ops = draw_ops(&root, &state);
        let (painted, inner) = ops
            .iter()
            .find_map(|op| match op {
                DrawOp::Quad {
                    id, rect, uniforms, ..
                } if id.contains("c") => {
                    let UniformValue::Vec4(v) = uniforms.get("inner_rect")? else {
                        return None;
                    };
                    Some((*rect, Rect::new(v[0], v[1], v[2], v[3])))
                }
                _ => None,
            })
            .expect("card quad with inner_rect");

        // SHADOW_SM recipe extents: layer 1 (dy 1, blur 3, spread 0)
        // dominates → sides 3, bottom 4. Stroke (1px) adds a 1.5px
        // halo floor on every side, which wins on the sides here.
        let (sides, _top, bottom) = crate::paint::shadow::shadow_extents(tokens::SHADOW_SM);
        let stroke_halo = 1.5_f32;
        let left = sides.max(stroke_halo);
        assert!(
            (inner.x - painted.x - left).abs() < 0.5,
            "left halo == effective recipe reach, painted.x={}, inner.x={}",
            painted.x,
            inner.x,
        );
        assert!(
            (painted.bottom() - inner.bottom() - bottom.max(stroke_halo)).abs() < 0.5,
            "bottom halo == effective recipe reach",
        );
    }

    /// Read the painted layout rect (== quad's `inner_rect` uniform) for
    /// the first quad whose id contains `key`. Falls back to the quad's
    /// `rect` for shaders that don't carry an `inner_rect` uniform.
    fn inner_rect_quad_for(root: &El, ui_state: &UiState, key: &str) -> Option<Rect> {
        use crate::shader::UniformValue;
        let ops = draw_ops(root, ui_state);
        for op in ops {
            if let DrawOp::Quad {
                id, rect, uniforms, ..
            } = op
                && id.contains(key)
            {
                if let Some(UniformValue::Vec4(v)) = uniforms.get("inner_rect") {
                    return Some(Rect::new(v[0], v[1], v[2], v[3]));
                }
                return Some(rect);
            }
        }
        None
    }

    fn find_computed(node: &El, key: &str) -> Option<Rect> {
        if node.key.as_deref() == Some(key) {
            return Some(node.computed_rect);
        }
        node.children.iter().find_map(|c| find_computed(c, key))
    }
}

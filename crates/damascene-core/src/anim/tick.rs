//! Visual-state animation tick — drives state envelopes (hover / press /
//! focus ring) and app-driven prop tracks (`fill`, `text_color`, etc.).
//!
//! The per-node animation records (`computed_id → NodeAnimations`: the
//! node's prop tracks and its envelope amounts) live in
//! [`crate::state::UiState`]. This module owns the per-node walker that
//! retargets, steps, and writes back — state envelopes go to the node's
//! record (read by `draw_ops`), app props mutate the `El`'s author
//! fields directly so the next build reads the eased value.
//!
//! The walk costs one map lookup per tracked node: the record holds
//! everything the node's props need, and a tick stamp on it (and on each
//! track) stands in for a set of what was visited.

use rustc_hash::FxHashMap;
// web_time::Instant works on wasm32 (std::time::Instant::now() panics there).
use web_time::Instant;

use crate::anim::{AnimProp, AnimValue, Animation, Timing};
use crate::palette::Palette;
use crate::state::query::target_in_subtree;
use crate::state::{AnimationMode, AnimationTrack, EnvelopeKind, NodeAnimations};
use crate::tree::{El, InteractionState, Kind};

/// Snapshot of the active hover / focus / press leaf-targets for a
/// frame. Threaded through the tick so each node can ask "is the hot
/// target equal to me, or a descendant of me?" without re-walking the
/// trackers per node.
#[derive(Copy, Clone, Default)]
pub(crate) struct HotTargets<'a> {
    pub hovered: Option<&'a str>,
    pub focused: Option<&'a str>,
    pub pressed: Option<&'a str>,
    /// The one `focus_within`-flagged node claiming the group ring this
    /// frame — the deepest flagged node on the root→focused path (see
    /// [`focus_within_claimant`]). `None` when nothing is focused or no
    /// flagged node contains the focused node.
    pub focus_within_claimant: Option<&'a str>,
}

/// Resolve the frame's `:focus-within` ring claimant: walk the
/// root→focused path (path-shaped `computed_id`s make "contains" a
/// prefix test) and return the **deepest** `focus_within`-flagged node
/// on it — the nearest flagged ancestor of the focused node, or the
/// focused node itself when flagged (CSS `:focus-within` matches self).
/// Exactly one flagged node claims per frame; every other flagged
/// node's ring target reads 0.0, which is what pins the nesting rule
/// "the nearest flagged ancestor wins".
pub(crate) fn focus_within_claimant(root: &El, focused: &str) -> Option<std::sync::Arc<str>> {
    let mut claimant = None;
    let mut node = root;
    loop {
        if node.focus_within {
            claimant = Some(node.computed_id.clone());
        }
        if node.computed_id.as_ref() == focused {
            break;
        }
        match node
            .children
            .iter()
            .find(|c| target_in_subtree(&c.computed_id, focused))
        {
            Some(next) => node = next,
            None => break,
        }
    }
    claimant
}

/// Per-frame pacing snapshot: the runner's [`AnimationMode`] plus the
/// user's reduced-motion preference. The two are orthogonal levers —
/// `Settled` freezes *everything* for headless determinism, while
/// `reduce_motion` settles only the movement-shaped props
/// ([`AnimProp::AppScale`] / [`AnimProp::AppTranslateX`] /
/// [`AnimProp::AppTranslateY`]) and leaves color/opacity easing, the
/// caret blink, and shader time alive (see [`crate::a11y`]).
#[derive(Copy, Clone)]
pub(crate) struct Pacing {
    pub mode: AnimationMode,
    pub reduce_motion: bool,
}

/// Movement-shaped props: the vestibular-trigger class that
/// `prefers-reduced-motion` settles instantly. Color and opacity props
/// keep easing — a fade is not motion.
fn is_movement(prop: AnimProp) -> bool {
    matches!(
        prop,
        AnimProp::AppScale | AnimProp::AppTranslateX | AnimProp::AppTranslateY
    )
}

/// App-driven props, processed *first* on nodes with `n.animate` set.
/// They write eased build-time values back to `n.fill` etc., so the
/// state pass that follows reads the already-eased value when computing
/// hover / press deltas. State visuals therefore compose on top of
/// app-driven motion without either tracker fighting the other.
const APP_PROPS: &[AnimProp] = &[
    AnimProp::AppFill,
    AnimProp::AppStroke,
    AnimProp::AppTextColor,
    AnimProp::AppOpacity,
    AnimProp::AppScale,
    AnimProp::AppTranslateX,
    AnimProp::AppTranslateY,
];

/// Per-node state envelopes, processed *after* app props. Always tracked
/// on keyed interactive nodes — no author opt-in. Each is a 0..1 amount
/// written to the node's record (`NodeAnimations::envelopes`);
/// `apply_state` in `draw_ops` mixes the build-time visual toward the
/// state-modulated visual based on it. Drives single-target visuals
/// (hover-lighten, press-darken, focus-ring fade) — exactly one node
/// owns each at a time.
const STATE_PROPS: &[AnimProp] = &[
    AnimProp::HoverAmount,
    AnimProp::PressAmount,
    AnimProp::FocusRingAlpha,
];

/// Subtree state envelopes, processed alongside `STATE_PROPS`. Each
/// tracks "is the active hover / focus / press target this node or any
/// descendant?" — multiple nodes can be hot simultaneously (every
/// ancestor of the leaf target). Drives region-shaped affordances
/// (`hover_alpha`, future hover-driven translate / scale / tint).
///
/// Tracked on every focusable node (so the draw-time cascade can read
/// the nearest focusable ancestor's envelope) and on every node
/// carrying `hover_alpha` (so a non-focusable wrapper — the action-pill
/// case — has a self-envelope to OR-merge with the inherited one).
const SUBTREE_PROPS: &[AnimProp] = &[
    AnimProp::SubtreeHoverAmount,
    AnimProp::SubtreePressAmount,
    AnimProp::SubtreeFocusAmount,
];

/// What one tick knows that is the same for every node.
#[derive(Copy, Clone)]
pub(crate) struct TickFrame<'a> {
    pub hot: HotTargets<'a>,
    pub focus_visible: bool,
    /// This tick's stamp (see [`NodeAnimations::seen`]).
    pub tick: u64,
    pub now: Instant,
    pub pacing: Pacing,
    pub palette: &'a Palette,
}

/// One walk of the tree by [`tick_node`].
pub(crate) struct Tick<'a> {
    pub nodes: &'a mut FxHashMap<std::sync::Arc<str>, NodeAnimations>,
    pub node_states: &'a FxHashMap<std::sync::Arc<str>, InteractionState>,
    pub frame: TickFrame<'a>,
    /// Set when any track is still in flight.
    pub needs_redraw: bool,
}

pub(crate) fn tick_node(node: &mut El, tick: &mut Tick<'_>) {
    if !node.computed_id.is_empty() {
        // App-driven props: on nodes that opted in via .animate(), or
        // that carry an enter transition (which needs the same
        // trackers; its timing doubles as the retarget timing when no
        // explicit .animate() is set).
        let app_timing = node
            .animate_timing()
            .or(node.enter_spec().map(|e| e.timing));
        // Per-node state envelopes: only on keyed interactive nodes;
        // the library always tracks these, no author opt-in. Two classes
        // of keyed-but-non-interactive node opt out, so their fill stays
        // static under the cursor instead of hover-lightening:
        //   - `Kind::Scrim` — keyed purely so click-outside routes to
        //     `{key}:dismiss` (#33: an opaque `OVERLAY_SCRIM` fill
        //     otherwise lightens on hover).
        //   - `Kind::Viewport` — keyed for `ViewportRequest` targeting +
        //     pan/zoom state; its fill is canvas chrome, and tracking the
        //     envelope made the background flicker as the pointer transits
        //     between it and keyed children (#110).
        // The same `#110` issue adds `no_hover()` as the general opt-out
        // for keyed-but-decorative nodes (graph nodes, layout anchors).
        // The focus ring is the one envelope that exception does not
        // cover: focus doesn't change as the pointer transits children,
        // so a focusable viewport tracks it (keyboard navigation, #144)
        // while its fill stays static under the cursor.
        let tracks_state_envelopes = node.key.is_some() && !node.no_hover;
        // Subtree envelopes: tracked on focusable nodes (so the
        // draw-time cascade can read the nearest focusable ancestor's
        // envelope) and on any node carrying `hover_alpha` (so
        // non-focusable wrappers — action pills, hover-revealed
        // badges — get a self-envelope to OR-merge with the inherited
        // one). Plain keyed-but-not-focusable nodes don't need them,
        // and a focusable `viewport()` is deliberately not a region
        // (see `El::is_interaction_region`).
        let tracks_subtree_envelopes = node.is_interaction_region() || node.hover_alpha.is_some();
        let chrome = matches!(node.kind, Kind::Scrim | Kind::Viewport);
        // Most nodes track nothing (plain text, layout boxes) and are
        // passed without touching the map: only a node of a class with
        // a prop to step is looked up. (A keyed Scrim or Viewport that
        // is not focusable steps none of the state props below.) Being
        // looked up does not make a node live — stepping a prop does,
        // see `process_prop` — so this test only has to let through
        // every node that will step one.
        if app_timing.is_some()
            || (tracks_state_envelopes && (!chrome || node.focusable))
            || (!tracks_state_envelopes && node.focus_within)
            || tracks_subtree_envelopes
        {
            let frame = tick.frame;
            // Only the per-node hover / press targets read the node's
            // interaction state; the map holds the few nodes that have
            // one.
            let state = if tracks_state_envelopes && !tick.node_states.is_empty() {
                tick.node_states
                    .get(&*node.computed_id)
                    .copied()
                    .unwrap_or_default()
            } else {
                InteractionState::default()
            };
            let record = tick.nodes.entry(node.computed_id.clone()).or_default();
            let needs_redraw = &mut tick.needs_redraw;
            if let Some(timing) = app_timing {
                for &prop in APP_PROPS {
                    process_prop(node, prop, timing, record, state, frame, needs_redraw);
                }
            }
            if tracks_state_envelopes {
                for &prop in STATE_PROPS {
                    if chrome && !(node.focusable && matches!(prop, AnimProp::FocusRingAlpha)) {
                        continue;
                    }
                    let timing = state_timing_for(prop);
                    process_prop(node, prop, timing, record, state, frame, needs_redraw);
                }
            } else if node.focus_within {
                // `:focus-within` chrome is usually unkeyed (input_group's
                // trough) and so skips the keyed-interactive tracking above
                // — but its group ring needs the same eased FocusRing
                // envelope a focused node gets, keyed by this node's id so
                // fade-out keeps easing after focus leaves the subtree.
                process_prop(
                    node,
                    AnimProp::FocusRingAlpha,
                    state_timing_for(AnimProp::FocusRingAlpha),
                    record,
                    state,
                    frame,
                    needs_redraw,
                );
            }
            if tracks_subtree_envelopes {
                for &prop in SUBTREE_PROPS {
                    let timing = state_timing_for(prop);
                    process_prop(node, prop, timing, record, state, frame, needs_redraw);
                }
            }
        }
    }
    for child in &mut node.children {
        tick_node(child, tick);
    }
}

fn process_prop(
    node: &mut El,
    prop: AnimProp,
    timing: Timing,
    record: &mut NodeAnimations,
    state: InteractionState,
    frame: TickFrame<'_>,
    needs_redraw: &mut bool,
) {
    let TickFrame {
        hot,
        focus_visible,
        tick,
        now,
        pacing,
        palette,
    } = frame;
    let Some(target) = compute_target(node, prop, state, hot, focus_visible, palette) else {
        return;
    };
    let index = match record.tracks.iter().position(|track| track.prop == prop) {
        Some(index) => index,
        None => {
            // First frame this (node, prop) is tracked — i.e. the node just
            // mounted (trackers are GC'd only when a node leaves the tree).
            // An enter transition seeds the tracker at its `from` value so
            // the prop eases in; everything else starts settled at target.
            let from = node
                .enter_spec()
                .and_then(|e| e.seed_for(prop, target))
                .unwrap_or(target);
            record.tracks.push(AnimationTrack {
                prop,
                seen: tick,
                anim: Animation::new(from, target, timing, now),
            });
            record.tracks.len() - 1
        }
    };
    // Stepping a prop is what makes the node, and the track, live for
    // this tick: the walk's end drops every record and track left
    // unstamped (`UiState::tick_visual_animations`). Not at the end of
    // this node's visit — another node may share its id (two siblings
    // under one key) and step the rest of the record's tracks later in
    // the walk.
    record.seen = tick;
    let track = &mut record.tracks[index];
    track.seen = tick;
    let anim = &mut track.anim;
    anim.retarget(target, now);
    let settled = match pacing.mode {
        // Reduced motion settles the movement props on the spot — the
        // tracker still exists (so a later preference flip resumes
        // easing seamlessly), it just always sits at its target. Enter
        // seeds for these props are neutralized by the same settle.
        AnimationMode::Live if pacing.reduce_motion && is_movement(prop) => {
            anim.settle();
            true
        }
        AnimationMode::Live => anim.step(now),
        AnimationMode::Settled => {
            anim.settle();
            true
        }
    };
    let current = anim.current;
    write_prop(node, prop, current, record);
    if !settled {
        *needs_redraw = true;
    }
}

/// Compute the visual target for `prop` based on the node's current
/// interaction state and its build-closure-supplied original value.
/// Returns `None` if the prop doesn't apply (e.g., a node with no fill
/// has no `AppFill` to animate).
///
/// `focus_visible` is the runtime-level `:focus-visible` flag (raised
/// by Tab / arrow nav, cleared by pointer-down). The focus-ring target
/// only goes to 1.0 when the node is focused *and* the ring is allowed
/// — either the runtime says so, or the node opts in via
/// `always_show_focus_ring`.
fn compute_target(
    n: &El,
    prop: AnimProp,
    state: InteractionState,
    hot: HotTargets<'_>,
    focus_visible: bool,
    palette: &Palette,
) -> Option<AnimValue> {
    let in_subtree = |target: Option<&str>| -> bool {
        target.is_some_and(|t| target_in_subtree(&n.computed_id, t))
    };
    match prop {
        AnimProp::HoverAmount => Some(AnimValue::Float(
            if matches!(state, InteractionState::Hover) {
                1.0
            } else {
                0.0
            },
        )),
        AnimProp::PressAmount => Some(AnimValue::Float(
            if matches!(state, InteractionState::Press) {
                1.0
            } else {
                0.0
            },
        )),
        AnimProp::FocusRingAlpha => Some(AnimValue::Float({
            // Focus ring is independent of hover / press: a focused node
            // that is also hovered keeps `state = Hover` (Hover wins
            // over Focus in `apply_to_state`), but the ring should still
            // be on. Read `focused` straight from the hot targets so
            // the ring's envelope doesn't fall off when the cursor
            // enters the focused element.
            //
            // `focus_within` nodes ring for the whole subtree instead:
            // their target follows the per-frame claimant (the nearest
            // flagged ancestor of the focused node — see
            // `focus_within_claimant`), gated by the flagged node's own
            // ring policy.
            let lit = if n.focus_within {
                hot.focus_within_claimant == Some(n.computed_id.as_ref())
            } else {
                hot.focused == Some(n.computed_id.as_ref())
            };
            if lit && (focus_visible || n.always_show_focus_ring) {
                1.0
            } else {
                0.0
            }
        })),
        AnimProp::SubtreeHoverAmount => Some(AnimValue::Float(if in_subtree(hot.hovered) {
            1.0
        } else {
            0.0
        })),
        AnimProp::SubtreePressAmount => Some(AnimValue::Float(if in_subtree(hot.pressed) {
            1.0
        } else {
            0.0
        })),
        // Subtree focus reveals on any focused descendant — including
        // pointer-focused ones (no `focus_visible` gate). The pattern
        // is "show me the close × on my focused tab", which a pointer
        // focus path should satisfy too.
        AnimProp::SubtreeFocusAmount => Some(AnimValue::Float(if in_subtree(hot.focused) {
            1.0
        } else {
            0.0
        })),
        // Resolve through the active palette so the integration walks
        // the user's palette's rgb space (e.g., slate blue's PRIMARY
        // (0,144,255)), not the compile-time baked default-dark rgb on
        // the token constant. Without this the in-flight color reads
        // against default-dark values and only snaps to the user's
        // palette when the animation settles — visible as a brief
        // wrong-palette flash mid-transition. `palette.resolve`
        // preserves the token name on the returned color, so settled
        // values stay tokenized for downstream palette swaps.
        AnimProp::AppFill => n.fill.map(|c| AnimValue::Color(palette.resolve(c))),
        AnimProp::AppStroke => n.stroke.map(|c| AnimValue::Color(palette.resolve(c))),
        AnimProp::AppTextColor => n.text_color.map(|c| AnimValue::Color(palette.resolve(c))),
        AnimProp::AppOpacity => Some(AnimValue::Float(n.opacity)),
        AnimProp::AppScale => Some(AnimValue::Float(n.scale)),
        AnimProp::AppTranslateX => Some(AnimValue::Float(n.translate.0)),
        AnimProp::AppTranslateY => Some(AnimValue::Float(n.translate.1)),
    }
}

/// Library-default timing for state-driven envelopes. Hover, press,
/// focus transitions (and their subtree analogues) are uniformly
/// snappy — overshoot on a 0..1 envelope reads as jitter, so we stick
/// to a near-critical preset.
fn state_timing_for(prop: AnimProp) -> Timing {
    match prop {
        AnimProp::HoverAmount
        | AnimProp::PressAmount
        | AnimProp::FocusRingAlpha
        | AnimProp::SubtreeHoverAmount
        | AnimProp::SubtreePressAmount
        | AnimProp::SubtreeFocusAmount => Timing::SPRING_QUICK,
        // App props don't reach this function — they pull timing from
        // the per-node `animate` setting in `tick_node`.
        _ => Timing::SPRING_QUICK,
    }
}

fn write_prop(n: &mut El, prop: AnimProp, value: AnimValue, record: &mut NodeAnimations) {
    match (prop, value) {
        (AnimProp::AppFill, AnimValue::Color(c)) => n.fill = Some(c),
        (AnimProp::AppStroke, AnimValue::Color(c)) => n.stroke = Some(c),
        (AnimProp::AppTextColor, AnimValue::Color(c)) => n.text_color = Some(c),
        (AnimProp::HoverAmount, AnimValue::Float(v)) => {
            record.set_envelope(EnvelopeKind::Hover, v.clamp(0.0, 1.0));
        }
        (AnimProp::PressAmount, AnimValue::Float(v)) => {
            record.set_envelope(EnvelopeKind::Press, v.clamp(0.0, 1.0));
        }
        (AnimProp::FocusRingAlpha, AnimValue::Float(v)) => {
            record.set_envelope(EnvelopeKind::FocusRing, v.clamp(0.0, 1.0));
        }
        (AnimProp::SubtreeHoverAmount, AnimValue::Float(v)) => {
            record.set_envelope(EnvelopeKind::SubtreeHover, v.clamp(0.0, 1.0));
        }
        (AnimProp::SubtreePressAmount, AnimValue::Float(v)) => {
            record.set_envelope(EnvelopeKind::SubtreePress, v.clamp(0.0, 1.0));
        }
        (AnimProp::SubtreeFocusAmount, AnimValue::Float(v)) => {
            record.set_envelope(EnvelopeKind::SubtreeFocus, v.clamp(0.0, 1.0));
        }
        (AnimProp::AppOpacity, AnimValue::Float(v)) => n.opacity = v.clamp(0.0, 1.0),
        (AnimProp::AppScale, AnimValue::Float(v)) => n.scale = v.max(0.0),
        (AnimProp::AppTranslateX, AnimValue::Float(v)) => n.translate.0 = v,
        (AnimProp::AppTranslateY, AnimValue::Float(v)) => n.translate.1 = v,
        _ => {}
    }
}

pub(crate) fn is_in_flight(anim: &Animation) -> bool {
    let cur = anim.current.channels();
    let tgt = anim.target.channels();
    if cur.n != tgt.n {
        return true;
    }
    for i in 0..cur.n {
        if (cur.v[i] - tgt.v[i]).abs() > f32::EPSILON {
            return true;
        }
        if anim.velocity.n == cur.n && anim.velocity.v[i].abs() > f32::EPSILON {
            return true;
        }
    }
    false
}

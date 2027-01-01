//! Visual animation, caret blink, and state-summary helpers.

use web_time::Instant;

use crate::anim::tick::{HotTargets, Pacing, Tick, TickFrame, is_in_flight, tick_node};
use crate::event::UiTarget;
use crate::palette::Palette;
use crate::tree::El;

use super::{AnimationMode, EnvelopeKind, UiState, caret_blink_alpha_for};

impl UiState {
    /// Current eased state envelope amount in `[0, 1]` for `(id, kind)`.
    /// Missing entries read as `0.0`.
    pub fn envelope(&self, id: &std::sync::Arc<str>, kind: EnvelopeKind) -> f32 {
        self.animation.envelope(id, kind)
    }

    /// Reset the caret-blink phase to "fully on": the painter holds
    /// the caret solid for `CARET_BLINK_GRACE` after this call before
    /// resuming the on/off cycle. Called whenever the user does
    /// something the caret should react to — focusing an input,
    /// moving the caret, replacing the selection.
    pub(crate) fn bump_caret_activity(&mut self, now: Instant) {
        self.caret.activity_at = Some(now);
        self.caret.blink_alpha = 1.0;
    }

    /// Walk the laid-out tree, retarget per-(node, prop) animations to
    /// the values implied by each node's current state, step them
    /// forward to `now`, and write back: app-driven props mutate the
    /// El's `fill` / `text_color` / `stroke` / `opacity` / `translate` /
    /// `scale` (so the next rebuild reads the eased value); state
    /// envelopes are written to the node's animation record for
    /// `draw_ops` to modulate visuals from.
    ///
    /// Returns `true` if any animation is still in flight; the host
    /// should request another redraw next frame.
    pub fn tick_visual_animations(
        &mut self,
        root: &mut El,
        now: Instant,
        palette: &Palette,
    ) -> bool {
        let mode = self.animation.mode;
        let pacing = Pacing {
            mode,
            reduce_motion: self.reduced_motion_active(),
        };
        // Snapshot the leaf hover/focus/press targets so the per-node
        // tick can derive subtree-membership without re-borrowing self.
        // The `:focus-within` ring claimant (nearest flagged ancestor of
        // the focused node) is resolved once here — a root→focused path
        // walk — so the per-node tick only compares ids.
        let claimant = self
            .focused
            .as_ref()
            .and_then(|t| crate::anim::tick::focus_within_claimant(root, &t.node_id));
        self.animation.tick += 1;
        let mut tick = Tick {
            nodes: &mut self.animation.nodes,
            node_states: &self.node_states.nodes,
            frame: TickFrame {
                hot: HotTargets {
                    hovered: self.hovered.as_ref().map(|t| t.node_id.as_ref()),
                    focused: self.focused.as_ref().map(|t| t.node_id.as_ref()),
                    pressed: self.pressed.as_ref().map(|t| t.node_id.as_ref()),
                    focus_within_claimant: claimant.as_deref(),
                },
                focus_visible: self.focus_visible,
                tick: self.animation.tick,
                now,
                pacing,
                palette,
            },
            needs_redraw: false,
        };
        tick_node(root, &mut tick);
        let mut needs_redraw = tick.needs_redraw;
        // GC, once the whole walk is done: a record no prop of which was
        // stepped belongs to a node that left the tree (or stopped
        // tracking anything), and a track not stepped no longer applies
        // to its node (it lost its key, its `.animate()`, its fill…).
        let stamp = self.animation.tick;
        self.animation.nodes.retain(|_, node| {
            if node.seen != stamp {
                return false;
            }
            if node.tracks.iter().any(|track| track.seen != stamp) {
                node.tracks.retain(|track| track.seen == stamp);
            }
            true
        });
        // Widget state lives as long as its node is one the tick
        // tracks: the records left are exactly those ids.
        if !self.widget_states.entries.is_empty() {
            let nodes = &self.animation.nodes;
            self.widget_states
                .entries
                .retain(|(id, _), _| nodes.contains_key(id.as_str()));
        }

        // Caret blink. Resolve the new alpha from the activity age,
        // then keep requesting redraws as long as a capture_keys node
        // is focused so the cycle keeps animating in idle frames.
        // `Settled` mode pins the caret to fully on so headless
        // single-frame snapshots don't randomly catch the off phase.
        if let Some(activity_at) = self.caret.activity_at {
            let alpha = match mode {
                AnimationMode::Settled => 1.0,
                AnimationMode::Live => {
                    caret_blink_alpha_for(now.saturating_duration_since(activity_at))
                }
            };
            self.caret.blink_alpha = alpha;
        }
        if mode == AnimationMode::Live && self.focused_node_captures_keys(root) {
            needs_redraw = true;
        }

        needs_redraw
    }

    /// Walk `root` and return whether the currently-focused node has
    /// `capture_keys` set. Used by the animation tick to keep
    /// requesting redraws while a text input is focused (so the caret
    /// blink keeps animating). Returns `false` when no node is focused
    /// or the focused node isn't in the tree.
    fn focused_node_captures_keys(&self, root: &El) -> bool {
        let Some(focused) = self.focused.as_ref() else {
            return false;
        };
        crate::runtime::find_capture_keys(root, &focused.node_id).unwrap_or(false)
    }

    /// Switch animation pacing. The default is [`AnimationMode::Live`];
    /// headless render binaries flip to [`AnimationMode::Settled`] so
    /// a single-frame snapshot reflects the post-animation visual
    /// without depending on integrator timing.
    pub fn set_animation_mode(&mut self, mode: AnimationMode) {
        self.animation.mode = mode;
    }

    /// Current animation pacing. Backends read this to gate
    /// time-driven shader uniforms (e.g. `frame.time`) so headless
    /// fixtures stay byte-identical regardless of when they ran.
    pub fn animation_mode(&self) -> AnimationMode {
        self.animation.mode
    }

    /// Whether any visual animation is still moving. The host's runner
    /// uses this (via the renderer's `PrepareResult`) to keep the redraw
    /// loop ticking only while there's motion.
    pub fn has_animations_in_flight(&self) -> bool {
        self.animation.animations().any(is_in_flight)
    }

    /// One-line summary of interactive state for diagnostic logging.
    /// Format: `hov=<key|->|press=<key|->|focus=<key|->|env={...}|in_flight=N`.
    /// Keep terse — this is intended for per-frame `console.log`.
    pub fn debug_summary(&self) -> String {
        let key = |t: &Option<UiTarget>| {
            t.as_ref()
                .map(|t| t.key.clone())
                .unwrap_or_else(|| "-".into())
        };
        let mut env: Vec<String> = self
            .animation
            .envelope_entries()
            .map(|(id, kind, v)| format!("{id}/{kind:?}={v:.3}"))
            .collect();
        env.sort();
        let in_flight = self
            .animation
            .animations()
            .filter(|a| is_in_flight(a))
            .count();
        format!(
            "hov={}|press={}|focus={}|env=[{}]|in_flight={}/{}",
            key(&self.hovered),
            key(&self.pressed),
            key(&self.focused),
            env.join(","),
            in_flight,
            self.animation.animations().count(),
        )
    }
}

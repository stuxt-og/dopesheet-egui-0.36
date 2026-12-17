use dopesheet::curve::{
    BakeOptions, BakeStep, EasingDir, EasingKind, EasingSpec, Extrapolation, Interpolation,
    SimplifyOptions, SmoothFilter, SmoothOptions, TangentMode, plan_bake_curve,
    plan_simplify_curve, plan_smooth_curve,
};
use dopesheet::error::{CoreError, Result};
use dopesheet::interaction::{
    HitTarget, KeyClipboard, MirrorAxis, PasteOptions, PasteTimeMode, QuantizeGrid, SelectionSet,
    TimelineSession, TrackMapping, plan_breakdown_tween, plan_copy_keys, plan_mirror_keys,
    plan_paste_keys, plan_quantize_keys, plan_set_key_tangents,
};
use dopesheet::model::{TimelineDoc, TrackKind, preview::ReadView};
use dopesheet::transaction::{EditDelta, EditOp, EditOutcome};
use dopesheet::{DopesheetWorkspace, KeyId, MultiViewHost, Tick, TimelinePaneView, TrackId};
use egui::Ui;

use crate::widget::EditTarget;
use crate::{DocumentStamp, ensure_unlocked};

/// Authoring commands executed against the saved right-click target.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ContextAction {
    Interpolation(Interpolation),
    Tangent(TangentMode),
    Extrapolation {
        pre: Option<Extrapolation>,
        post: Option<Extrapolation>,
    },
    Copy,
    /// Paste the clipboard on the hit track at the captured time.
    Paste,
    Mirror(MirrorAxis),
    Breakdown {
        at_tick: Tick,
        factor: f64,
    },
    Quantize(QuantizeGrid),
    Simplify(SimplifyOptions),
    Smooth(SmoothOptions),
    Bake(BakeOptions),
}

#[derive(Clone, Copy, Debug)]
struct LockedTarget {
    stamp: DocumentStamp,
    hit: HitTarget,
    track: TrackId,
    key: Option<KeyId>,
    kind: std::mem::Discriminant<TrackKind>,
    tick: Tick,
}

impl LockedTarget {
    fn validate(self, doc: &TimelineDoc) -> Result<&TrackKind> {
        self.stamp.validate(doc)?;
        ensure_unlocked(doc, self.track)?;
        let kind = doc
            .track(self.track)
            .ok_or(CoreError::InvalidHandle("track"))?
            .kind();
        if std::mem::discriminant(kind) != self.kind {
            return Err(CoreError::TrackKindMismatch { track: self.track });
        }
        if let Some(key) = self.key {
            let valid = match kind {
                TrackKind::Curve(curve) => curve.dense_index(key).is_some(),
                TrackKind::Quat(curve) => curve.dense_index(key).is_some(),
                TrackKind::Discrete(curve) => curve.dense_index(key).is_some(),
                _ => false,
            };
            if !valid {
                return Err(CoreError::InvalidHandle("key"));
            }
        }
        Ok(kind)
    }

    fn selection(self) -> Result<SelectionSet> {
        let key = self
            .key
            .ok_or(CoreError::EditRejected("right-click a key first"))?;
        Ok(SelectionSet {
            keys: vec![(self.track, key)],
            ..SelectionSet::default()
        })
    }
}

/// A branch-bound context menu and a value-owned key clipboard.
///
/// Right-click captures a key independently of the pane selection. Key commands act on the hit's
/// primary key. Track processing and extrapolation act on the curve that owns that hit.
#[derive(Debug, Default)]
pub struct ContextMenuState {
    target: Option<LockedTarget>,
    clipboard: Option<KeyClipboard>,
}

impl ContextMenuState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Locks the target using the core hit oracle in the current filtered projection.
    /// Synchronize the session after external edits before opening the menu.
    pub fn lock_target(
        &mut self,
        doc: &TimelineDoc,
        session: &TimelineSession,
        local_px: (f32, f32),
    ) -> Result<HitTarget> {
        self.target = None;
        let hit = session.hit_test_point(doc, local_px)?;
        let (track, key, exact_tick) = match hit {
            HitTarget::Key { track, keys } => (track, Some(keys.primary), Some(keys.tick)),
            HitTarget::TangentHandle { track, key, .. } => (
                track,
                Some(key),
                doc.curve_track(track)?.key(key).map(|key| key.tick),
            ),
            HitTarget::TrackRow { track }
            | HitTarget::ClipBody { track, .. }
            | HitTarget::ClipEdge { track, .. }
            | HitTarget::Marker { track, .. } => (track, None, None),
            HitTarget::SummaryKey { group_track, tick } => (group_track, None, Some(tick)),
            _ => return Ok(hit),
        };
        let kind = doc
            .track(track)
            .ok_or(CoreError::InvalidHandle("track"))?
            .kind();
        let tick = if let Some(tick) = exact_tick {
            tick
        } else {
            session
                .viewport
                .x_to_tick_real(f64::from(local_px.0))?
                .round_tick()
                .ok_or(CoreError::ArithmeticOverflow)?
        };
        self.target = Some(LockedTarget {
            stamp: DocumentStamp::capture(doc),
            hit,
            track,
            key,
            kind: std::mem::discriminant(kind),
            tick,
        });
        Ok(hit)
    }

    pub fn hit(&self) -> Option<HitTarget> {
        self.target.map(|target| target.hit)
    }

    pub fn clipboard(&self) -> Option<&KeyClipboard> {
        self.clipboard.as_ref()
    }

    pub fn set_clipboard(&mut self, clipboard: KeyClipboard) {
        self.clipboard = Some(clipboard);
    }

    pub(crate) fn clear_target(&mut self) {
        self.target = None;
    }

    /// Executes a previously captured menu command for a single-view workspace.
    /// A stale head, changed track kind or locked ancestor rejects the command atomically.
    pub fn execute(
        &mut self,
        workspace: &mut DopesheetWorkspace,
        action: ContextAction,
    ) -> Result<bool> {
        self.apply(&mut EditTarget::Single(workspace), action)
    }

    /// Executes a previously captured menu command against the shared host history.
    pub fn execute_pane(
        &mut self,
        host: &mut MultiViewHost,
        pane: &mut TimelinePaneView,
        action: ContextAction,
    ) -> Result<bool> {
        self.apply(&mut EditTarget::Pane { host, pane }, action)
    }

    pub(crate) fn apply(
        &mut self,
        target: &mut EditTarget<'_>,
        action: ContextAction,
    ) -> Result<bool> {
        let locked = self
            .target
            .ok_or(CoreError::EditRejected("no context menu target"))?;
        let doc = target.doc();
        locked.validate(doc)?;
        let track = locked.track;
        let collision_policy = target.session().key_collision_policy;
        let (outcome, label) = match action {
            ContextAction::Copy => {
                self.clipboard = Some(plan_copy_keys(doc, &locked.selection()?)?);
                return Ok(false);
            }
            ContextAction::Paste => {
                let clipboard = self
                    .clipboard
                    .as_ref()
                    .ok_or(CoreError::EditRejected("key clipboard is empty"))?;
                (
                    plan_paste_keys(
                        doc,
                        clipboard,
                        PasteOptions {
                            time_mode: PasteTimeMode::AtPlayhead(locked.tick),
                            track_mapping: TrackMapping::SingleTargetTrack(track),
                            collision_policy,
                            ..PasteOptions::default()
                        },
                    )?,
                    "Paste keys",
                )
            }
            ContextAction::Interpolation(interpolation) => (
                plan_set_key_tangents(doc, &locked.selection()?, Some(interpolation), None, true)?,
                "Set interpolation",
            ),
            ContextAction::Tangent(tangent) => (
                plan_set_key_tangents(doc, &locked.selection()?, None, Some(tangent), true)?,
                "Set tangent mode",
            ),
            ContextAction::Extrapolation { pre, post } => {
                let curve = doc.curve_track(track)?;
                let pre_extrapolation = pre.unwrap_or(curve.pre_extrapolation);
                let post_extrapolation = post.unwrap_or(curve.post_extrapolation);
                if pre_extrapolation == curve.pre_extrapolation
                    && post_extrapolation == curve.post_extrapolation
                {
                    return Ok(false);
                }
                (
                    EditOutcome::Changed(EditDelta::new(
                        doc,
                        vec![EditOp::SetCurveSettings {
                            track,
                            smooth_mode: curve.smooth_mode,
                            pre_extrapolation,
                            post_extrapolation,
                            cyclic_handles: curve.cyclic_handles,
                        }],
                    )),
                    "Set extrapolation",
                )
            }
            ContextAction::Mirror(axis) => (
                plan_mirror_keys(doc, &locked.selection()?, axis)?,
                "Mirror keys",
            ),
            ContextAction::Breakdown { at_tick, factor } => (
                plan_breakdown_tween(doc, &[track], at_tick, factor, None)?,
                "Breakdown tween",
            ),
            ContextAction::Quantize(grid) => (
                plan_quantize_keys(doc, &locked.selection()?, grid, collision_policy)?,
                "Quantize keys",
            ),
            ContextAction::Simplify(options) => (
                plan_simplify_curve(doc, track, None, &[], options)?,
                "Simplify curve",
            ),
            ContextAction::Smooth(options) => (
                plan_smooth_curve(doc, track, None, options)?,
                "Smooth curve",
            ),
            ContextAction::Bake(options) => (
                plan_bake_curve(doc, track, ReadView::Committed, options)?,
                "Bake curve",
            ),
        };
        target.apply_outcome(outcome, label)
    }

    pub(crate) fn menu(
        &self,
        ui: &mut Ui,
        doc: &TimelineDoc,
        session: &TimelineSession,
    ) -> Option<ContextAction> {
        let Some(target) = self.target else {
            ui.label("Right-click a key or curve track");
            return None;
        };
        let kind = match target.validate(doc) {
            Ok(kind) => kind,
            Err(error) => {
                ui.label(error.to_string());
                ui.label("Reopen the menu to refresh the target.");
                return None;
            }
        };
        let scalar = matches!(kind, TrackKind::Curve(_));
        let key_track = scalar || matches!(kind, TrackKind::Quat(_) | TrackKind::Discrete(_));
        if !key_track {
            ui.label("No key authoring commands for this track");
            return None;
        }
        let mut action = None;
        if let Some(entry) = doc.track(target.track) {
            ui.strong(&entry.properties().name);
        }
        if scalar && target.key.is_some() {
            ui.menu_button("Interpolation", |ui| {
                for (label, interpolation) in [
                    ("Constant", Interpolation::Constant),
                    ("Linear", Interpolation::Linear),
                    ("Bezier", Interpolation::CubicBezier),
                ] {
                    command(
                        ui,
                        &mut action,
                        label,
                        ContextAction::Interpolation(interpolation),
                    );
                }
                ui.menu_button("Easing", |ui| {
                    for (label, kind) in [
                        ("Quad", EasingKind::Quad),
                        ("Cubic", EasingKind::Cubic),
                        ("Quart", EasingKind::Quart),
                        ("Quint", EasingKind::Quint),
                        ("Sine", EasingKind::Sine),
                        ("Expo", EasingKind::Expo),
                        ("Circ", EasingKind::Circ),
                        ("Back", EasingKind::Back),
                        ("Bounce", EasingKind::Bounce),
                        ("Elastic", EasingKind::Elastic),
                    ] {
                        ui.menu_button(label, |ui| {
                            for (label, dir) in [
                                ("In", EasingDir::In),
                                ("Out", EasingDir::Out),
                                ("In / Out", EasingDir::InOut),
                            ] {
                                command(
                                    ui,
                                    &mut action,
                                    label,
                                    ContextAction::Interpolation(Interpolation::Easing(
                                        EasingSpec { kind, dir },
                                    )),
                                );
                            }
                        });
                    }
                });
            });
            ui.menu_button("Tangents", |ui| {
                for (label, tangent) in [
                    ("Auto clamped", TangentMode::AutoClamped),
                    ("Auto", TangentMode::Auto),
                    ("Vector", TangentMode::Vector),
                    ("Aligned", TangentMode::Aligned),
                    ("Free", TangentMode::Free),
                ] {
                    command(ui, &mut action, label, ContextAction::Tangent(tangent));
                }
            });
        }
        if scalar {
            ui.menu_button("Extrapolation", |ui| {
                for (pre, label) in [(true, "Before"), (false, "After")] {
                    ui.menu_button(label, |ui| {
                        for (label, mode) in [
                            ("Hold", Extrapolation::Hold),
                            ("Linear", Extrapolation::Linear),
                            ("Cycle", Extrapolation::Cycle),
                            ("Cycle with offset", Extrapolation::CycleWithOffset),
                            ("Ping-pong", Extrapolation::PingPong),
                        ] {
                            command(
                                ui,
                                &mut action,
                                label,
                                ContextAction::Extrapolation {
                                    pre: pre.then_some(mode),
                                    post: (!pre).then_some(mode),
                                },
                            );
                        }
                    });
                }
            });
        }
        ui.separator();
        ui.add_enabled_ui(target.key.is_some(), |ui| {
            command(ui, &mut action, "Copy key", ContextAction::Copy);
        });
        ui.add_enabled_ui(self.clipboard.is_some(), |ui| {
            command(ui, &mut action, "Paste at hit", ContextAction::Paste);
        });
        let playhead = session
            .playback
            .playhead
            .round_tick()
            .unwrap_or_else(|| session.playback.playhead.floor_tick());
        if target.key.is_some() {
            ui.menu_button("Mirror", |ui| {
                command(
                    ui,
                    &mut action,
                    "Time about playhead",
                    ContextAction::Mirror(MirrorAxis::Time(playhead)),
                );
                if scalar {
                    command(
                        ui,
                        &mut action,
                        "Value about zero",
                        ContextAction::Mirror(MirrorAxis::Value(0.0)),
                    );
                }
            });
            ui.menu_button("Quantize", |ui| {
                command(
                    ui,
                    &mut action,
                    "Frames",
                    ContextAction::Quantize(QuantizeGrid::FrameRate(doc.timebase().frame_rate)),
                );
                command(
                    ui,
                    &mut action,
                    "Quarter-beat",
                    ContextAction::Quantize(QuantizeGrid::MusicalSubdivision {
                        beats_per_step: 0.25,
                    }),
                );
            });
        }
        if scalar {
            ui.separator();
            ui.menu_button("Breakdown at playhead", |ui| {
                for (label, factor) in [("25%", 0.25), ("50%", 0.5), ("75%", 0.75)] {
                    command(
                        ui,
                        &mut action,
                        label,
                        ContextAction::Breakdown {
                            at_tick: playhead,
                            factor,
                        },
                    );
                }
            });
            command(
                ui,
                &mut action,
                "Simplify curve",
                ContextAction::Simplify(SimplifyOptions::default()),
            );
            command(
                ui,
                &mut action,
                "Smooth curve",
                ContextAction::Smooth(SmoothOptions {
                    filter: SmoothFilter::MovingAverage { window_radius: 2 },
                    pin_endpoints: true,
                }),
            );
            command(
                ui,
                &mut action,
                "Bake at frame rate",
                ContextAction::Bake(BakeOptions::new(BakeStep::FrameRate(
                    doc.timebase().frame_rate,
                ))),
            );
        }
        action
    }
}

fn command(ui: &mut Ui, selected: &mut Option<ContextAction>, label: &str, action: ContextAction) {
    if ui.button(label).clicked() {
        *selected = Some(action);
        ui.close();
    }
}

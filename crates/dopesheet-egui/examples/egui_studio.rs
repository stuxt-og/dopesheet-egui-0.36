//! A host-independent studio scene. Run with `cargo run -p dopesheet-egui --example egui_studio`.
//! An egui backend can call `Studio::ui` from its regular frame loop.

use dopesheet::curve::{
    CurveModifier, EasingDir, EasingKind, EasingSpec, Interpolation, KeyTangent, TangentMode,
    WaveBlend, WaveShape,
};
use dopesheet::interaction::LoopMode;
use dopesheet::model::{
    Clip, ClipLoopMode, ClipPlacementPolicy, ClipTrack, CurveKey, CurveTrack, Marker, MarkerTrack,
    TimelineDoc, TrackKind, TrackProperties, TransitionCurve, UnitTag,
};
use dopesheet::nle::PlanResult;
use dopesheet::time::ruler::RulerMode;
use dopesheet::transaction::{EditDelta, EditOp};
use dopesheet::view::{
    TrackFilter, ViewMode, Viewport2D, VisibleClip, VisibleClipMediaSegment, YAxisMode,
};
use dopesheet::{
    DocId, DopesheetWorkspace, FLICKS_PER_SECOND, FrameRate, PayloadId, Result, TempoCurve,
    TempoMap, TempoPoint, Tick, TickRange, TickReal, TimeSigChange, TimeSigMap, Timebase, TrackId,
};
use dopesheet_egui::{
    ClipContentPainter, CurveField, CurveFieldConfig, CurvePreset, TimelineHistoryPanel,
    TimelineInspector, TimelineTheme, TimelineWidget,
};
use egui::{Color32, Context, Painter, Rect, Stroke, pos2, vec2};

fn seconds(value: f64) -> Tick {
    Tick((value * FLICKS_PER_SECOND as f64).round() as i64)
}

fn range(start: f64, duration: f64) -> Result<TickRange> {
    TickRange::try_new(seconds(start), seconds(duration))
}

fn add_track(
    doc: &mut TimelineDoc,
    parent: Option<TrackId>,
    kind: TrackKind,
    name: &str,
    unit: UnitTag,
) -> Result<TrackId> {
    let track = doc.add_track(parent, kind)?;
    doc.set_track_properties(
        track,
        TrackProperties {
            name: name.into(),
            unit,
            ..TrackProperties::default()
        },
    )?;
    Ok(track)
}

fn curve(keys: &[(f64, f64)], interpolation: Interpolation) -> Result<CurveTrack> {
    let mut track = CurveTrack::default();
    for &(time, value) in keys {
        track.insert_key(CurveKey::new(
            seconds(time),
            value,
            KeyTangent {
                interpolation,
                tangent_mode: TangentMode::Free,
                in_dt: -0.36 * FLICKS_PER_SECOND as f64,
                out_dt: 0.38 * FLICKS_PER_SECOND as f64,
                ..KeyTangent::default()
            },
        ))?;
    }
    Ok(track)
}

fn timebase() -> Result<Timebase> {
    Ok(Timebase {
        frame_rate: FrameRate::NTSC_29_97,
        tempo_map: TempoMap::try_new(
            FLICKS_PER_SECOND,
            vec![
                TempoPoint::try_new(0.0, 120.0, TempoCurve::LinearRamp)?,
                TempoPoint::try_new(16.0, 132.0, TempoCurve::Constant)?,
            ],
        )?,
        time_sig_map: TimeSigMap::try_new(vec![
            TimeSigChange {
                bar: 0,
                numerator: 4,
                denominator: 4,
                beat_grouping: None,
            },
            TimeSigChange {
                bar: 2,
                numerator: 7,
                denominator: 8,
                beat_grouping: None,
            },
        ])?,
        ..Timebase::default()
    })
}

/// Procedural media preview using the projected source map, including ping-pong laps.
#[derive(Debug, Default)]
pub(crate) struct Waveform;

impl ClipContentPainter for Waveform {
    fn paint_clip_content(
        &mut self,
        painter: &Painter,
        clip: &VisibleClip,
        segments: &[VisibleClipMediaSegment],
        rect: Rect,
    ) {
        let center = rect.top() + rect.height() * 0.70;
        let amplitude = (rect.height() * 0.24).max(1.0);
        let color = Color32::from_rgb(126, 190, 232).gamma_multiply(0.63);
        for segment in segments {
            let width = segment.x1 - segment.x0;
            if width <= 0.0 {
                continue;
            }
            let left = rect.left() + segment.x0 - clip.x0;
            let count = (width / 2.0).ceil().max(1.0) as u32;
            let start =
                segment.source_start_tick.diff_f64(TickReal::ZERO) / FLICKS_PER_SECOND as f64;
            let delta = segment.source_end_tick.diff_f64(segment.source_start_tick)
                / FLICKS_PER_SECOND as f64;
            for index in 0..=count {
                let u = f64::from(index) / f64::from(count);
                let t = delta.mul_add(u, start);
                let envelope = 0.18 + 0.82 * (t * 5.1).sin().abs();
                let sample = (t * 101.0)
                    .sin()
                    .abs()
                    .mul_add(0.65, (t * 37.0).cos().abs() * 0.35);
                let height = amplitude * (envelope * sample) as f32;
                let x = width.mul_add(u as f32, left);
                painter.line_segment(
                    [pos2(x, center - height), pos2(x, center + height)],
                    Stroke::new(1.0_f32, color),
                );
            }
            if segment.x0 > clip.x0 {
                painter.line_segment(
                    [
                        pos2(left, rect.top() + 2.0),
                        pos2(left, rect.bottom() - 2.0),
                    ],
                    Stroke::new(
                        1.0_f32,
                        Color32::from_rgb(170, 207, 255).gamma_multiply(0.4),
                    ),
                );
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct Studio {
    pub workspace: DopesheetWorkspace,
    timeline: TimelineWidget,
    inspector: TimelineInspector,
    history: TimelineHistoryPanel,
    curve_field: CurveField,
    waveform: Waveform,
}

impl Studio {
    pub(crate) fn new() -> Result<Self> {
        let mut doc = TimelineDoc::new(DocId(42));
        doc.set_timebase(timebase()?)?;
        let group = add_track(
            &mut doc,
            None,
            TrackKind::Group,
            "Camera rig",
            UnitTag::Unitless,
        )?;
        let mut translate = curve(
            &[
                (0.35, -0.2),
                (1.7, 0.85),
                (3.1, 0.32),
                (4.65, 1.02),
                (6.2, 0.24),
                (7.65, 0.7),
            ],
            Interpolation::CubicBezier,
        )?;
        let selected = translate.dense_to_key()[2];
        let mut selected_data = translate.key(selected).expect("authored key");
        selected_data.tangent.in_dv = 0.18;
        selected_data.tangent.out_dv = 0.28;
        translate.update_key(selected, selected_data)?;
        let x = add_track(
            &mut doc,
            Some(group),
            TrackKind::Curve(translate),
            "Translate X",
            UnitTag::Meters,
        )?;
        let roll = curve(
            &[
                (0.6, -0.04),
                (2.2, 0.48),
                (3.9, -0.10),
                (5.6, 0.70),
                (7.5, 0.18),
            ],
            Interpolation::Easing(EasingSpec {
                kind: EasingKind::Sine,
                dir: EasingDir::InOut,
            }),
        )?;
        add_track(
            &mut doc,
            Some(group),
            TrackKind::Curve(roll),
            "Camera roll",
            UnitTag::Radians,
        )?;
        let mut mocap = CurveTrack::default();
        for i in 0..100_000_i64 {
            let tick = Tick(i * (8 * FLICKS_PER_SECOND / 100_000));
            let value = -0.53 + 0.23 * (i as f64 * 0.0041).sin() + 0.045 * (i as f64 * 0.29).sin();
            mocap.insert_key(CurveKey::new(
                tick,
                value,
                KeyTangent {
                    interpolation: Interpolation::Linear,
                    tangent_mode: TangentMode::Free,
                    ..KeyTangent::default()
                },
            ))?;
        }
        add_track(
            &mut doc,
            None,
            TrackKind::Curve(mocap),
            "Mocap spine",
            UnitTag::Radians,
        )?;
        let mut wave = curve(
            &[
                (0.0, 0.1),
                (2.0, -0.1),
                (4.25, 0.15),
                (6.2, -0.04),
                (8.0, 0.12),
            ],
            Interpolation::Linear,
        )?;
        wave.add_modifier(CurveModifier::Wave {
            shape: WaveShape::Sine,
            blend: WaveBlend::Additive,
            period_ticks: FLICKS_PER_SECOND as f64 * 0.65,
            amplitude: 0.12,
            phase: 0.0,
            offset: 0.0,
            range: None,
        })?;
        add_track(
            &mut doc,
            None,
            TrackKind::Curve(wave),
            "Wave modulation",
            UnitTag::Normalized01,
        )?;
        let gate = curve(
            &[(0.0, -0.95), (2.8, -0.80), (5.1, -0.95), (7.6, -0.85)],
            Interpolation::Constant,
        )?;
        add_track(
            &mut doc,
            None,
            TrackKind::Curve(gate),
            "Playback gate",
            UnitTag::Unitless,
        )?;
        let takes = add_track(
            &mut doc,
            None,
            TrackKind::Clip(ClipTrack::new(ClipPlacementPolicy::AllowCrossfadeOverlap)),
            "Action takes",
            UnitTag::Unitless,
        )?;
        let left = doc.add_clip(
            takes,
            Clip::new(
                range(0.35, 3.15)?,
                seconds(1.0),
                FrameRate::FPS_24,
                PayloadId(101),
            )?,
        )?;
        let right = doc.add_clip(
            takes,
            Clip::new(
                range(2.75, 3.1)?,
                seconds(3.0),
                FrameRate::FPS_24,
                PayloadId(102),
            )?,
        )?;
        doc.add_clip(
            takes,
            Clip::new(
                range(6.05, 1.65)?,
                seconds(2.0),
                FrameRate::FPS_24,
                PayloadId(103),
            )?,
        )?;
        let audio = add_track(
            &mut doc,
            None,
            TrackKind::Clip(ClipTrack::default()),
            "Audio bed",
            UnitTag::Unitless,
        )?;
        let mut loop_clip = Clip::new(
            range(0.15, 7.55)?,
            seconds(0.3),
            FrameRate::FPS_24,
            PayloadId(201),
        )?;
        loop_clip.available_range = Some(range(0.0, 1.65)?);
        loop_clip.loop_mode = ClipLoopMode::PingPong;
        loop_clip.fade_in = seconds(0.08);
        loop_clip.fade_out = seconds(0.18);
        doc.add_clip(audio, loop_clip)?;
        let markers = add_track(
            &mut doc,
            None,
            TrackKind::Marker(MarkerTrack::default()),
            "Markers",
            UnitTag::Unitless,
        )?;
        for (time, duration, name, payload) in [
            (0.8, 0.0, "Intro", 301),
            (3.8, 1.30, "Take 02", 302),
            (6.85, 0.0, "Cut", 303),
        ] {
            doc.add_marker(
                markers,
                Marker::new(range(time, duration)?, PayloadId(payload), name.into()),
            )?;
        }
        add_track(
            &mut doc,
            None,
            TrackKind::Curve(CurveTrack::default()),
            "Unused channel",
            UnitTag::Unitless,
        )?;
        let viewport = Viewport2D {
            time_spanned: 8.0 * FLICKS_PER_SECOND as f64,
            value_min: -1.25,
            value_max: 1.35,
            ruler_mode: RulerMode::Musical,
            mode: ViewMode::Split {
                split_ratio: 0.56,
                y_mode: YAxisMode::Raw,
            },
            ..Viewport2D::default()
        };
        let mut workspace = DopesheetWorkspace::from_doc(doc, viewport);
        workspace.session_mut().viewport.layout.row_height_px = 34.0;
        workspace.session_mut().viewport.layout.ruler_height_px = 32.0;
        workspace.set_track_filter(TrackFilter {
            name_query: "a".into(),
            animated_only: true,
            selected_only: false,
        });
        workspace.session_mut().playback.playhead = seconds(3.45).into();
        workspace.session_mut().playback.loop_mode = LoopMode::Range(range(1.0, 5.8)?);
        selected_data.value = 0.58;
        let edit = EditDelta::new(
            workspace.doc(),
            vec![EditOp::UpdateCurveKey {
                track: x,
                id: selected,
                key: selected_data,
            }],
        );
        workspace.apply_edit(&edit, "Adjust camera pose")?;
        let edit = EditDelta::new(
            workspace.doc(),
            vec![EditOp::SetCrossfadeCurve {
                track: takes,
                left,
                right,
                curve: TransitionCurve::SmoothStep,
            }],
        );
        workspace.apply_edit(&edit, "Shape crossfade")?;
        selected_data.value = 0.69;
        let edit = EditDelta::new(
            workspace.doc(),
            vec![EditOp::UpdateCurveKey {
                track: x,
                id: selected,
                key: selected_data,
            }],
        );
        workspace.apply_edit(&edit, "Refine translation")?;
        workspace.undo()?;
        workspace.session_mut().selection.keys.push((x, selected));
        Ok(Self {
            workspace,
            timeline: TimelineWidget::new(),
            inspector: TimelineInspector::new(),
            history: TimelineHistoryPanel::new(),
            curve_field: CurveField::new(DocId(43), CurvePreset::EaseInOut)?,
            waveform: Waveform,
        })
    }

    pub(crate) fn ui(&mut self, root_ui: &mut egui::Ui) -> PlanResult<()> {
        egui::Panel::top("studio-title").show(root_ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Dopesheet Studio");
                ui.separator();
                ui.weak("Camera sequence / Take 02");

                ui.with_layout(
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        ui.weak("100,000 mocap keys");
                    },
                );
            });
        });

        egui::Panel::right("studio-inspector")
            .resizable(false)
            .exact_size(270.0)
            .show(root_ui, |ui| -> PlanResult<()> {
                self.inspector.show(ui, &mut self.workspace)?;
                ui.add_space(12.0);
                ui.separator();

                self.history.show(ui, &mut self.workspace)?;
                ui.add_space(12.0);
                ui.separator();

                ui.heading("Parameters");
                self.curve_field.show(
                    ui,
                    "Blend response",
                    &CurveFieldConfig {
                        preview_size: [246.0, 84.0],
                        ..CurveFieldConfig::default()
                    },
                )?;

                Ok(())
            })
            .inner?;

        egui::CentralPanel::default()
            .show(root_ui, |ui| {
                self.timeline.show_with_painter(
                    ui,
                    &mut self.workspace,
                    &mut self.waveform,
                )
            })
            .inner?;

        Ok(())
    }
}

#[cfg_attr(test, allow(dead_code))]
fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let ctx = Context::default();
    TimelineTheme::dark_studio().apply_visuals(&ctx);
    let mut studio = Studio::new()?;
    let mut result = Ok(());
    let output = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 760.0))),
            ..egui::RawInput::default()
        },
        |ctx| {
            result = studio.ui(ctx);
        },
    );
    result?;
    let primitives = ctx.tessellate(output.shapes, output.pixels_per_point);
    println!(
        "Rendered {} clipped primitives with {} dense curve strips",
        primitives.len(),
        studio.workspace.snapshot().m4_strips.len()
    );
    Ok(())
}

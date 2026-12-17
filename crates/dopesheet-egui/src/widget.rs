use dopesheet::error::{CoreError, Result};
use dopesheet::eval::EvalInterval;
use dopesheet::interaction::{
    CursorHint, InputOutcome, LoopMode, Modifiers, PlayState, PlaybackController, PointerButton,
    TimelineInput, TimelineKey, TimelineSession,
};
use dopesheet::model::{TimelineDoc, TrackFlags};
use dopesheet::nle::PlanResult;
use dopesheet::time::ruler::RulerMode;
use dopesheet::transaction::{EditDelta, EditOp, EditOutcome, HistoryStack};
use dopesheet::view::{TimelineViewSnapshot, ViewMode, VisibleTrackRow, YAxisMode};
use dopesheet::{
    DopesheetWorkspace, MultiViewHost, Tick, TickRange, TickReal, TimelinePaneView, TrackId,
};
use egui::{
    ComboBox, CursorIcon, Event, Id, Key, MouseWheelUnit, Pos2, Rect, Response, Sense, Ui, Vec2,
    pos2, vec2,
};

use crate::draw::{
    header_rect, header_row_layout, header_rows_clip, render_headers, render_timeline,
};
use crate::{
    ClipContentPainter, ContextMenuState, DocumentStamp, StackLabel, TimelineTheme,
    ensure_unlocked, format_playhead_readout,
};

/// Configuration shared by single-view and controlled timeline widgets.
#[derive(Clone, Copy, Debug)]
pub struct TimelineWidgetConfig {
    pub theme: TimelineTheme,
    pub track_header_width: f32,
    /// Range to enable when Loop is clicked, or the visible time window by default.
    pub loop_range: Option<TickRange>,
}

impl Default for TimelineWidgetConfig {
    fn default() -> Self {
        Self {
            theme: TimelineTheme::default(),
            track_header_width: 228.0,
            loop_range: None,
        }
    }
}

/// Effects produced by a widget frame. Edits have already been published into history.
#[derive(Clone, Copy, Debug, Default)]
pub struct TimelineWidgetOutput {
    /// Data canvas in screen coordinates, excluding the header column.
    pub canvas_rect: Option<Rect>,
    pub canvas_hovered: bool,
    pub needs_redraw: bool,
    pub needs_tick: bool,
    /// Latest transport traversal or seek initiated by this widget.
    pub playback_interval: Option<EvalInterval>,
}

impl TimelineWidgetOutput {
    fn accept(&mut self, outcome: &InputOutcome) {
        self.needs_redraw |= outcome.needs_redraw;
        self.needs_tick = outcome.needs_tick;
        if outcome.playback_interval.is_some() {
            self.playback_interval = outcome.playback_interval;
        }
    }
}

/// Per-view timeline interaction state. Keep one widget alongside each workspace or pane.
#[derive(Debug, Default)]
pub struct TimelineWidget {
    pub config: TimelineWidgetConfig,
    context_menu: ContextMenuState,
    grabbed: Option<egui::PointerButton>,
    hovered: bool,
    last_frame: Option<u64>,
    last_input_frame: Option<u64>,
    frame_output: TimelineWidgetOutput,
    y_mode: YAxisMode,
    split_ratio: Option<f32>,
    previous_loop: Option<TickRange>,
    graph_rows: Vec<VisibleTrackRow>,
    row_drag: Option<RowDrag>,
}

impl TimelineWidget {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fills the available region and advances the single-view transport once per frame.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        workspace: &mut DopesheetWorkspace,
    ) -> PlanResult<TimelineWidgetOutput> {
        self.show_target(ui, &mut EditTarget::Single(workspace), None)
    }

    /// Single-view timeline with host-owned clip media painting.
    pub fn show_with_painter(
        &mut self,
        ui: &mut Ui,
        workspace: &mut DopesheetWorkspace,
        clip_painter: &mut dyn ClipContentPainter,
    ) -> PlanResult<TimelineWidgetOutput> {
        self.show_target(ui, &mut EditTarget::Single(workspace), Some(clip_painter))
    }

    /// Shows a controlled pane. Advance shared playback with [`MultiViewHost::step_playback`]
    /// once in the host before showing the panes.
    pub fn show_pane(
        &mut self,
        ui: &mut Ui,
        host: &mut MultiViewHost,
        pane: &mut TimelinePaneView,
    ) -> PlanResult<TimelineWidgetOutput> {
        self.show_target(ui, &mut EditTarget::Pane { host, pane }, None)
    }

    /// Controlled pane with host-owned clip media painting.
    pub fn show_pane_with_painter(
        &mut self,
        ui: &mut Ui,
        host: &mut MultiViewHost,
        pane: &mut TimelinePaneView,
        clip_painter: &mut dyn ClipContentPainter,
    ) -> PlanResult<TimelineWidgetOutput> {
        self.show_target(ui, &mut EditTarget::Pane { host, pane }, Some(clip_painter))
    }

    pub const fn context_menu(&self) -> &ContextMenuState {
        &self.context_menu
    }

    pub fn context_menu_mut(&mut self) -> &mut ContextMenuState {
        &mut self.context_menu
    }

    /// Cancels captured input when a single-view widget is hidden by the host.
    pub fn cancel_input(&mut self, workspace: &mut DopesheetWorkspace) -> PlanResult<()> {
        self.cancel_target(&mut EditTarget::Single(workspace))
    }

    /// Cancels captured input when a controlled pane is hidden by the host.
    pub fn cancel_pane_input(
        &mut self,
        host: &mut MultiViewHost,
        pane: &mut TimelinePaneView,
    ) -> PlanResult<()> {
        self.cancel_target(&mut EditTarget::Pane { host, pane })
    }

    fn cancel_target(&mut self, target: &mut EditTarget<'_>) -> PlanResult<()> {
        self.grabbed = None;
        self.hovered = false;
        self.row_drag = None;
        self.context_menu.clear_target();
        target.input(TimelineInput::WindowBlur)?;
        Ok(())
    }

    fn show_target(
        &mut self,
        ui: &mut Ui,
        target: &mut EditTarget<'_>,
        clip_painter: Option<&mut dyn ClipContentPainter>,
    ) -> PlanResult<TimelineWidgetOutput> {
        target.sync()?;
        let id = (target.doc().instance_id(), target.session().id());
        ui.push_id(id, |ui| {
            let frame = frame_id(ui);
            let new_frame = self.last_frame != Some(frame);
            let mut out = if new_frame {
                self.last_frame = Some(frame);
                TimelineWidgetOutput::default()
            } else {
                self.frame_output
            };
            if new_frame
                && matches!(target, EditTarget::Single(_))
                && target.session().playback.state == PlayState::Playing
            {
                let dt = ui.input(|input| f64::from(input.stable_dt.max(0.0)));
                let ticks =
                    TickReal::try_from_f64(dt * target.doc().timebase().ticks_per_second as f64)?;
                out.accept(&target.input(TimelineInput::TickDt(ticks))?);
            }
            self.toolbar(ui, target, &mut out)?;
            if self.config.track_header_width > 0.0 {
                self.filters(ui, target, &mut out)?;
            }
            let size = ui.available_size();
            self.canvas(ui, target, size, clip_painter, &mut out)?;
            out.needs_tick = target.session().playback.state == PlayState::Playing;
            if out.needs_tick || out.needs_redraw {
                ui.ctx().request_repaint();
            }
            self.frame_output = out;
            Ok(out)
        })
        .inner
    }

    fn toolbar(
        &mut self,
        ui: &mut Ui,
        target: &mut EditTarget<'_>,
        out: &mut TimelineWidgetOutput,
    ) -> PlanResult<()> {
        let drop_frame_supported = target.doc().timebase().frame_rate.to_smpte(0, true).is_ok();
        if !drop_frame_supported
            && matches!(
                target.session().viewport.ruler_mode,
                RulerMode::Smpte { drop_frame: true }
            )
        {
            target.session_mut().viewport.ruler_mode = RulerMode::Smpte { drop_frame: false };
            out.needs_redraw = true;
        }
        ui.horizontal_wrapped(|ui| -> PlanResult<()> {
            let playing = target.session().playback.state == PlayState::Playing;
            if ui
                .selectable_label(playing, if playing { "Pause" } else { "Play" })
                .on_hover_text("Play / pause (Space)")
                .clicked()
            {
                out.accept(&key_input(target, TimelineKey::Space)?);
            }
            if ui
                .button("Stop")
                .on_hover_text("Stop and rewind to the first item")
                .clicked()
            {
                self.cancel_target(target)?;
                let mut playback = target.session().playback;
                playback.state = PlayState::Paused;
                target.set_playback(playback);
                out.accept(&key_input(target, TimelineKey::Home)?);
            }
            let range = target.session().playback.loop_mode.range();
            if ui.selectable_label(range.is_some(), "Loop").clicked() {
                let mut playback = target.session().playback;
                playback.loop_mode = if let Some(range) = range {
                    self.previous_loop = Some(range);
                    LoopMode::None
                } else {
                    let viewport = target.session().viewport;
                    let visible = viewport.time_max().ok().and_then(|end| {
                        let start = viewport.time_min.floor_tick();
                        let duration = i64::try_from(end.floor_tick().diff_i128(start)).ok()?;
                        TickRange::try_new(start, Tick(duration)).ok()
                    });
                    self.previous_loop
                        .or(self.config.loop_range)
                        .or(visible)
                        .filter(|range| !range.is_empty())
                        .map_or(LoopMode::None, LoopMode::Range)
                };
                target.set_playback(playback);
                out.needs_redraw = true;
            }
            let mut readout = StackLabel::<64>::new();
            format_playhead_readout(
                target.doc().timebase(),
                target.session().viewport.ruler_mode,
                target.session().playback.playhead,
                &mut readout,
            );
            ui.label(
                egui::RichText::new(readout.as_str())
                    .monospace()
                    .color(self.config.theme.playhead)
                    .size(13.0),
            );
            ui.separator();
            for undo in [true, false] {
                let label = if undo {
                    target.history().undo_label()
                } else {
                    target.history().redo_label()
                };
                let button = ui.add_enabled(
                    label.is_some(),
                    egui::Button::new(if undo { "Undo" } else { "Redo" }),
                );
                if button
                    .on_hover_text(label.unwrap_or(if undo {
                        "Nothing to undo"
                    } else {
                        "Nothing to redo"
                    }))
                    .clicked()
                {
                    self.cancel_target(target)?;
                    out.needs_redraw |= target.history_step(undo)?;
                }
            }
            ui.separator();
            self.view_controls(ui, target, out, drop_frame_supported)?;
            let snap = target.session().snap_config.enabled_time
                || target.session().snap_config.enabled_value;
            if ui
                .selectable_label(snap, "Snap")
                .on_hover_text("Toggle time and value snapping")
                .clicked()
            {
                let config = &mut target.session_mut().snap_config;
                config.enabled_time = !snap;
                config.enabled_value = !snap;
                out.needs_redraw = true;
            }
            let cage = target.session().retime_cage_enabled;
            if ui
                .selectable_label(cage, "Retime")
                .on_hover_text("Show the retime cage for selected keys")
                .clicked()
            {
                target.session_mut().retime_cage_enabled = !cage;
                out.needs_redraw = true;
            }
            if ui
                .button("Fit All")
                .on_hover_text("Frame the timeline (F frames the selection)")
                .clicked()
            {
                self.cancel_target(target)?;
                let session = target.session_mut();
                let selection = std::mem::take(&mut session.selection);
                let selected_only =
                    std::mem::replace(&mut session.track_filter.selected_only, false);
                let fit = key_input(target, TimelineKey::KeyF);
                target.session_mut().selection = selection;
                target.session_mut().track_filter.selected_only = selected_only;
                out.accept(&fit?);
            }
            Ok(())
        })
        .inner
    }

    fn view_controls(
        &mut self,
        ui: &mut Ui,
        target: &mut EditTarget<'_>,
        out: &mut TimelineWidgetOutput,
        drop_frame_supported: bool,
    ) -> PlanResult<()> {
        let mut view = match target.session().viewport.mode {
            ViewMode::GraphEditor { y_mode } => {
                self.y_mode = y_mode;
                1
            }
            ViewMode::Split {
                split_ratio,
                y_mode,
            } => {
                self.y_mode = y_mode;
                self.split_ratio = Some(split_ratio);
                2
            }
            _ => 0,
        };
        let before = (view, self.y_mode);
        ComboBox::from_id_salt("view")
            .width(64.0)
            .selected_text(["Dope", "Graph", "Split"][view])
            .show_ui(ui, |ui| {
                for (index, label) in ["Dope", "Graph", "Split"].into_iter().enumerate() {
                    ui.selectable_value(&mut view, index, label);
                }
            });
        let axis_label = |axis| match axis {
            YAxisMode::Normalized => "Norm",
            YAxisMode::GroupedByUnit => "Unit",
            _ => "Raw",
        };
        ComboBox::from_id_salt("axis")
            .width(52.0)
            .selected_text(axis_label(self.y_mode))
            .show_ui(ui, |ui| {
                for axis in [
                    YAxisMode::Raw,
                    YAxisMode::Normalized,
                    YAxisMode::GroupedByUnit,
                ] {
                    ui.selectable_value(&mut self.y_mode, axis, axis_label(axis));
                }
            });
        if before != (view, self.y_mode) {
            self.cancel_target(target)?;
            target.session_mut().viewport.mode = match view {
                1 => ViewMode::GraphEditor {
                    y_mode: self.y_mode,
                },
                2 => ViewMode::Split {
                    split_ratio: self.split_ratio.unwrap_or(0.54),
                    y_mode: self.y_mode,
                },
                _ => ViewMode::DopeSheet,
            };
            out.needs_redraw = true;
        }
        let mut ruler = target.session().viewport.ruler_mode;
        let ruler_label = |mode| match mode {
            RulerMode::Seconds => "Seconds",
            RulerMode::Frames => "Frames",
            RulerMode::Smpte { drop_frame: false } => "SMPTE",
            RulerMode::Smpte { drop_frame: true } => "SMPTE DF",
            RulerMode::Musical => "Musical",
        };
        ComboBox::from_id_salt("ruler")
            .width(80.0)
            .selected_text(ruler_label(ruler))
            .show_ui(ui, |ui| {
                for mode in [
                    RulerMode::Seconds,
                    RulerMode::Frames,
                    RulerMode::Smpte { drop_frame: false },
                    RulerMode::Smpte { drop_frame: true },
                    RulerMode::Musical,
                ] {
                    let supported = drop_frame_supported
                        || !matches!(mode, RulerMode::Smpte { drop_frame: true });
                    ui.add_enabled_ui(supported, |ui| {
                        ui.selectable_value(&mut ruler, mode, ruler_label(mode))
                            .on_disabled_hover_text(
                                "Drop-frame timecode requires 29.97 or 59.94 fps",
                            );
                    });
                }
            });
        if ruler != target.session().viewport.ruler_mode {
            target.session_mut().viewport.ruler_mode = ruler;
            out.needs_redraw = true;
        }
        Ok(())
    }

    fn filters(
        &mut self,
        ui: &mut Ui,
        target: &mut EditTarget<'_>,
        out: &mut TimelineWidgetOutput,
    ) -> PlanResult<()> {
        let changed = ui
            .horizontal_wrapped(|ui| {
                let filter = &mut target.session_mut().track_filter;
                ui.label(egui::RichText::new("Outliner").color(self.config.theme.muted_text));
                let mut changed = ui
                    .add(
                        egui::TextEdit::singleline(&mut filter.name_query)
                            .desired_width(150.0)
                            .hint_text("Search tracks"),
                    )
                    .changed();
                if ui
                    .add_enabled(!filter.name_query.is_empty(), egui::Button::new("Clear"))
                    .clicked()
                {
                    filter.name_query.clear();
                    changed = true;
                }
                if ui
                    .selectable_label(filter.animated_only, "Anim")
                    .on_hover_text("Show animated tracks")
                    .clicked()
                {
                    filter.animated_only = !filter.animated_only;
                    changed = true;
                }
                if ui
                    .selectable_label(filter.selected_only, "Sel")
                    .on_hover_text("Show selected tracks and tracks owning selected items")
                    .clicked()
                {
                    filter.selected_only = !filter.selected_only;
                    changed = true;
                }
                changed
            })
            .inner;
        if changed {
            self.cancel_target(target)?;
            target.session_mut().viewport.scroll_y_px = 0.0;
            out.needs_redraw = true;
        }
        Ok(())
    }

    /// Compact canvas used by the inline curve editor.
    pub(crate) fn show_canvas(
        &mut self,
        ui: &mut Ui,
        workspace: &mut DopesheetWorkspace,
        size: Vec2,
    ) -> PlanResult<()> {
        let mut target = EditTarget::Single(workspace);
        target.sync()?;
        self.canvas(
            ui,
            &mut target,
            size,
            None,
            &mut TimelineWidgetOutput::default(),
        )
    }

    fn canvas(
        &mut self,
        ui: &mut Ui,
        target: &mut EditTarget<'_>,
        size: Vec2,
        clip_painter: Option<&mut dyn ClipContentPainter>,
        out: &mut TimelineWidgetOutput,
    ) -> PlanResult<()> {
        let dimension = |value: f32| {
            if value.is_finite() {
                value.max(1.0)
            } else {
                1.0
            }
        };
        let size = vec2(dimension(size.x), dimension(size.y));
        let header_width = self
            .config
            .track_header_width
            .clamp(0.0, (size.x - 1.0).min(size.x * 0.48));
        let (full_rect, _) = ui.allocate_exact_size(size, Sense::hover());
        let canvas = Rect::from_min_max(full_rect.min + vec2(header_width, 0.0), full_rect.max);
        let viewport = &mut target.session_mut().viewport;
        viewport.canvas_px = (canvas.width(), canvas.height());
        viewport.layout.header_width_px = header_width;
        let response = ui.interact(
            canvas,
            ui.id().with("timeline-canvas"),
            Sense::click_and_drag(),
        );
        out.canvas_rect = Some(canvas);
        out.canvas_hovered = response.hovered();
        self.canvas_input(ui, &response, target, out)?;
        let mut menu_action = None;
        response.context_menu(|ui| {
            menu_action = self.context_menu.menu(ui, target.doc(), target.session());
        });
        if let Some(action) = menu_action {
            out.needs_redraw |= self.context_menu.apply(target, action)?;
        }
        self.scroll_headers(ui, canvas, target, out)?;
        self.rebuild(target)?;
        if header_width > 0.0
            && let Some(action) = self.header_input(ui, canvas, target)
        {
            Self::apply_row_action(target, action)?;
            out.needs_redraw = true;
            self.rebuild(target)?;
        }
        let viewport = &target.session().viewport;
        let theme = &self.config.theme;
        render_timeline(
            ui.painter(),
            canvas,
            target.doc(),
            viewport,
            target.snapshot(),
            theme,
            clip_painter,
        );
        render_headers(
            ui.painter(),
            canvas,
            target.doc(),
            viewport,
            self.rows(target),
            theme,
        );
        if let Some(drag) = self.row_drag {
            let header = header_rect(canvas, viewport);
            let clip = header_rows_clip(header, viewport);
            if let Some(pointer) = ui.input(|input| input.pointer.hover_pos())
                && let Some((row, after)) = drop_row(
                    self.rows(target),
                    target.doc(),
                    drag.track,
                    header,
                    clip,
                    pointer,
                )
            {
                let rect = header_row_layout(header, row).row;
                let y = if after { rect.bottom() } else { rect.top() };
                ui.painter().with_clip_rect(clip).line_segment(
                    [pos2(header.left() + 3.0, y), pos2(header.right() - 3.0, y)],
                    egui::Stroke::new(2.0_f32, theme.snap),
                );
            }
        }
        Ok(())
    }

    fn rebuild(&mut self, target: &mut EditTarget<'_>) -> Result<()> {
        // Graph snapshots omit row primitives. Project the same filter once for the outliner,
        // using the core row oracle rather than reproducing its visibility rules in egui.
        self.graph_rows.clear();
        let mode = target.session().viewport.mode;
        if self.config.track_header_width > 0.0 && matches!(mode, ViewMode::GraphEditor { .. }) {
            target.session_mut().viewport.mode = ViewMode::DopeSheet;
            let result = target.rebuild();
            target.session_mut().viewport.mode = mode;
            result?;
            self.graph_rows
                .extend_from_slice(&target.snapshot().visible_rows);
        }
        target.rebuild()
    }

    fn rows<'a>(&'a self, target: &'a EditTarget<'_>) -> &'a [VisibleTrackRow] {
        if matches!(target.session().viewport.mode, ViewMode::GraphEditor { .. }) {
            &self.graph_rows
        } else {
            &target.snapshot().visible_rows
        }
    }

    fn scroll_headers(
        &self,
        ui: &Ui,
        canvas: Rect,
        target: &mut EditTarget<'_>,
        out: &mut TimelineWidgetOutput,
    ) -> PlanResult<()> {
        if self.grabbed.is_some()
            || self.row_drag.is_some()
            || !ui.is_enabled()
            || !ui.input(|input| input.focused)
        {
            return Ok(());
        }
        let header = header_rect(canvas, &target.session().viewport);
        let rows = header_rows_clip(header, &target.session().viewport);
        let (pointer, dy) = ui.input(|input| (input.pointer.hover_pos(), input.smooth_scroll_delta.y));
        if let Some(pointer) =
            pointer.filter(|&point| rows.contains(point) && ui.rect_contains_pointer(rows))
            && dy != 0.0
        {
            let mode = target.session().viewport.mode;
            if matches!(mode, ViewMode::GraphEditor { .. }) {
                target.session_mut().viewport.mode = ViewMode::DopeSheet;
            }
            let result = target.input(TimelineInput::Wheel {
                delta_x: 0.0,
                delta_y: -dy,
                pointer_px: (0.5, pointer.y - canvas.top()),
                modifiers: Modifiers::default(),
            });
            target.session_mut().viewport.mode = mode;
            out.accept(&result?);
        }
        Ok(())
    }

    fn canvas_input(
        &mut self,
        ui: &Ui,
        response: &Response,
        target: &mut EditTarget<'_>,
        out: &mut TimelineWidgetOutput,
    ) -> PlanResult<()> {
        let (focused, pointer, events) = ui.input(|input| {
            (
                input.focused,
                input.pointer.interact_pos(),
                input.events.clone(),
            )
        });
        let frame = frame_id(ui);
        if self.last_input_frame == Some(frame) {
            return Ok(());
        }
        self.last_input_frame = Some(frame);
        if !focused || !response.enabled() {
            self.cancel_target(target)?;
            return Ok(());
        }
        let eligible = response.hovered() || response.is_pointer_button_down_on();
        let local = |point: Pos2| {
            (
                point.x - response.rect.left(),
                point.y - response.rect.top(),
            )
        };
        let mut current = pointer;
        let mut key_focus = response.has_focus();
        for event in events {
            match event {
                Event::PointerMoved(pos) => {
                    current = Some(pos);
                    if self.grabbed.is_some() || (eligible && response.rect.contains(pos)) {
                        let outcome = target.input(TimelineInput::PointerMove {
                            pointer_px: local(pos),
                            modifiers: ui.input(|input| modifiers(input.modifiers)),
                        })?;
                        ui.ctx().set_cursor_icon(cursor_icon(outcome.cursor));
                        out.accept(&outcome);
                    }
                }
                Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers: egui_modifiers,
                } => {
                    current = Some(pos);
                    let mods = modifiers(egui_modifiers);
                    if pressed && eligible && response.rect.contains(pos) && self.grabbed.is_none()
                    {
                        response.request_focus();
                        key_focus = true;
                        if button == egui::PointerButton::Secondary {
                            self.context_menu.lock_target(
                                target.doc(),
                                target.session(),
                                local(pos),
                            )?;
                        } else if let Some(mapped) = pointer_button(button) {
                            let outcome = target.input(TimelineInput::PointerDown {
                                button: mapped,
                                pointer_px: local(pos),
                                modifiers: mods,
                            })?;
                            if outcome.consumed {
                                self.grabbed = Some(button);
                            }
                            out.accept(&outcome);
                        }
                    } else if !pressed && self.grabbed == Some(button) {
                        self.grabbed = None;
                        if let Some(mapped) = pointer_button(button) {
                            out.accept(&target.input(TimelineInput::PointerUp {
                                button: mapped,
                                pointer_px: local(pos),
                                modifiers: mods,
                            })?);
                        }
                    } else if pressed && !response.rect.contains(pos) {
                        key_focus = false;
                    }
                }
                Event::PointerGone => {
                    current = None;
                    if self.grabbed.is_some() {
                        self.cancel_target(target)?;
                    }
                }
                Event::MouseWheel {
                    unit,
                    delta,
                    phase: egui::TouchPhase::Move,
                    modifiers: egui_modifiers,
                } if eligible && self.grabbed.is_none() => {
                    if let Some(pos) = current.filter(|&pos| response.rect.contains(pos)) {
                        let points = delta
                            * match unit {
                                MouseWheelUnit::Point => 1.0,
                                MouseWheelUnit::Line => 40.0,
                                MouseWheelUnit::Page => response.rect.height(),
                            };
                        let mods = modifiers(egui_modifiers);
                        let pointer_px = local(pos);
                        let in_graph = target.session().viewport.pane_y_ranges().graph.is_some_and(
                            |(top, bottom)| pointer_px.1 >= top && pointer_px.1 < bottom,
                        );
                        let zoom = mods.ctrl || mods.command || (mods.alt && in_graph);
                        out.accept(&target.input(TimelineInput::Wheel {
                            delta_x: -points.x,
                            delta_y: if zoom { points.y } else { -points.y },
                            pointer_px,
                            modifiers: mods,
                        })?);
                    }
                }
                Event::Key {
                    key,
                    pressed: true,
                    repeat: false,
                    modifiers: egui_modifiers,
                    ..
                } if key_focus && !response.context_menu_opened() => {
                    let mods = modifiers(egui_modifiers);
                    if (mods.ctrl || mods.command)
                        && self.grabbed.is_none()
                        && matches!(key, Key::Z | Key::Y)
                    {
                        out.needs_redraw |= target.history_step(key == Key::Z && !mods.shift)?;
                    } else if let Some(key) = timeline_key(key) {
                        out.accept(&target.input(TimelineInput::KeyDown {
                            key,
                            modifiers: mods,
                        })?);
                        if key == TimelineKey::Escape {
                            self.grabbed = None;
                        }
                    }
                }
                _ => {}
            }
        }
        if self
            .grabbed
            .is_some_and(|button| !ui.input(|input| input.pointer.button_down(button)))
        {
            self.cancel_target(target)?;
        }
        if self.grabbed.is_none() && (eligible || self.hovered) {
            let pointer_px = current
                .filter(|&pos| eligible && response.rect.contains(pos))
                .map_or((-1.0, -1.0), local);
            let outcome = target.input(TimelineInput::PointerMove {
                pointer_px,
                modifiers: ui.input(|input| modifiers(input.modifiers)),
            })?;
            if eligible {
                ui.ctx().set_cursor_icon(cursor_icon(outcome.cursor));
            }
            out.accept(&outcome);
        }
        self.hovered = eligible;
        Ok(())
    }

    fn header_input(
        &mut self,
        ui: &Ui,
        canvas: Rect,
        target: &EditTarget<'_>,
    ) -> Option<RowAction> {
        let viewport = &target.session().viewport;
        let header = header_rect(canvas, viewport);
        let clip = header_rows_clip(header, viewport).intersect(ui.clip_rect());
        let rows = self.rows(target);
        let mut action = None;
        let mut started = None;
        let stamp = DocumentStamp::capture(target.doc());
        for &row in rows {
            let layout = header_row_layout(header, row);
            let id = ui.id().with(("track", row.track_id));
            if let Some(rect) = layout.collapse
                && interact_rect(ui, rect, clip, id.with("collapse"), Sense::click())
                    .is_some_and(|response| response.clicked())
            {
                action = Some(RowAction::Collapse(row.track_id));
            }
            if let Some(response) = interact_rect(
                ui,
                layout.name,
                clip,
                id.with("name"),
                Sense::click_and_drag(),
            ) {
                if response.clicked() {
                    let mods = ui.input(|input| input.modifiers);
                    action = Some(RowAction::Select(row.track_id, mods.ctrl || mods.command));
                }
                if response.drag_started_by(egui::PointerButton::Primary)
                    && !crate::track_locked(target.doc(), row.track_id)
                {
                    started = Some(RowDrag {
                        track: row.track_id,
                        stamp,
                    });
                }
                response.context_menu(|ui| {
                    for (direction, label) in [(false, "Move up"), (true, "Move down")] {
                        let move_action =
                            adjacent_move(target.doc(), row.track_id, direction, stamp);
                        if ui
                            .add_enabled(
                                move_action.is_some()
                                    && !crate::track_locked(target.doc(), row.track_id),
                                egui::Button::new(label),
                            )
                            .clicked()
                        {
                            action = move_action;
                            ui.close();
                        }
                    }
                });
                if let Some(entry) = target.doc().track(row.track_id) {
                    response.on_hover_text(format!(
                        "{}\nDrag to reorder siblings",
                        entry.properties().name
                    ));
                }
            }
            if let Some(rects) = layout.flags {
                for ((rect, flag), label) in rects
                    .into_iter()
                    .zip([TrackFlags::MUTE, TrackFlags::SOLO, TrackFlags::LOCKED])
                    .zip(["Mute track", "Solo track", "Lock track"])
                {
                    if interact_rect(ui, rect, clip, id.with(label), Sense::click())
                        .is_some_and(|response| response.on_hover_text(label).clicked())
                    {
                        action = Some(RowAction::Flag(row.track_id, flag, label));
                    }
                }
            }
        }
        let released =
            ui.input(|input| input.pointer.button_released(egui::PointerButton::Primary));
        let pointer = ui.input(|input| input.pointer.interact_pos());
        if let Some(drag) = self.row_drag.filter(|_| released)
            && let Some((row, after)) = pointer
                .and_then(|point| drop_row(rows, target.doc(), drag.track, header, clip, point))
        {
            let before = if after {
                next_sibling(target.doc(), row.track_id, drag.track)
            } else {
                Some(row.track_id)
            };
            action = Some(RowAction::Move {
                track: drag.track,
                before,
                stamp: drag.stamp,
            });
        }
        if released || !ui.input(|input| input.pointer.primary_down()) {
            self.row_drag = None;
        } else if started.is_some() {
            self.row_drag = started;
        }
        action
    }

    fn apply_row_action(target: &mut EditTarget<'_>, action: RowAction) -> Result<()> {
        match action {
            RowAction::Select(track, toggle) => {
                let selection = &mut target.session_mut().selection;
                if toggle {
                    if let Some(index) = selection.tracks.iter().position(|&id| id == track) {
                        selection.tracks.remove(index);
                    } else {
                        selection.tracks.push(track);
                    }
                } else {
                    selection.clear();
                    selection.tracks.push(track);
                }
            }
            RowAction::Collapse(track) => {
                let collapsed = &mut target.session_mut().collapsed_tracks;
                if let Some(index) = collapsed.iter().position(|&id| id == track) {
                    collapsed.remove(index);
                } else {
                    collapsed.push(track);
                }
            }
            RowAction::Flag(track, flag, label) => {
                let mut properties = target
                    .doc()
                    .track(track)
                    .ok_or(CoreError::InvalidHandle("track"))?
                    .properties()
                    .clone();
                properties.flags.set(flag, !properties.flags.contains(flag));
                let delta = EditDelta::new(
                    target.doc(),
                    vec![EditOp::SetTrackProperties { track, properties }],
                );
                target.apply_edit(&delta, label)?;
            }
            RowAction::Move {
                track,
                before,
                stamp,
            } => {
                stamp.validate(target.doc())?;
                ensure_unlocked(target.doc(), track)?;
                let entry = target
                    .doc()
                    .track(track)
                    .ok_or(CoreError::InvalidHandle("track"))?;
                let parent = entry.parent();
                if before != Some(track) && before != next_sibling(target.doc(), track, track) {
                    let delta = EditDelta::new(
                        target.doc(),
                        vec![EditOp::MoveTrack {
                            track,
                            parent,
                            insert_before: before,
                        }],
                    );
                    target.apply_edit(&delta, "Move track")?;
                }
            }
        }
        Ok(())
    }
}

fn interact_rect(ui: &Ui, rect: Rect, clip: Rect, id: Id, sense: Sense) -> Option<Response> {
    let rect = rect.intersect(clip);
    rect.is_positive().then(|| ui.interact(rect, id, sense))
}

#[derive(Clone, Copy, Debug)]
struct RowDrag {
    track: TrackId,
    stamp: DocumentStamp,
}

#[derive(Clone, Copy, Debug)]
enum RowAction {
    Select(TrackId, bool),
    Collapse(TrackId),
    Flag(TrackId, TrackFlags, &'static str),
    Move {
        track: TrackId,
        before: Option<TrackId>,
        stamp: DocumentStamp,
    },
}

fn siblings(doc: &TimelineDoc, track: TrackId) -> Option<&[TrackId]> {
    let tree = doc.track_tree();
    Some(match tree.get(track)?.parent() {
        Some(parent) => tree.children_of(parent)?,
        None => tree.roots(),
    })
}

fn next_sibling(doc: &TimelineDoc, track: TrackId, exclude: TrackId) -> Option<TrackId> {
    let siblings = siblings(doc, track)?;
    let index = siblings.iter().position(|&id| id == track)?;
    siblings[index + 1..]
        .iter()
        .copied()
        .find(|&id| id != exclude)
}

fn adjacent_move(
    doc: &TimelineDoc,
    track: TrackId,
    down: bool,
    stamp: DocumentStamp,
) -> Option<RowAction> {
    let siblings = siblings(doc, track)?;
    let index = siblings.iter().position(|&id| id == track)?;
    let before = if down {
        siblings.get(index + 1)?;
        siblings.get(index + 2).copied()
    } else {
        Some(*siblings.get(index.checked_sub(1)?)?)
    };
    Some(RowAction::Move {
        track,
        before,
        stamp,
    })
}

fn drop_row(
    rows: &[VisibleTrackRow],
    doc: &TimelineDoc,
    track: TrackId,
    header: Rect,
    clip: Rect,
    pointer: Pos2,
) -> Option<(VisibleTrackRow, bool)> {
    if !clip.contains(pointer) {
        return None;
    }
    let parent = doc.track(track)?.parent();
    rows.iter()
        .copied()
        .filter(|row| {
            row.track_id != track
                && doc
                    .track(row.track_id)
                    .is_some_and(|entry| entry.parent() == parent)
        })
        .find_map(|row| {
            let rect = header_row_layout(header, row).row;
            rect.contains(pointer)
                .then_some((row, pointer.y > rect.center().y))
        })
}

fn key_input(target: &mut EditTarget<'_>, key: TimelineKey) -> PlanResult<InputOutcome> {
    target.input(TimelineInput::KeyDown {
        key,
        modifiers: Modifiers::default(),
    })
}

fn modifiers(mods: egui::Modifiers) -> Modifiers {
    Modifiers {
        shift: mods.shift,
        ctrl: mods.ctrl,
        alt: mods.alt,
        command: mods.command,
    }
}

fn frame_id(ui: &Ui) -> u64 {
    // egui can discard the first layout pass and call the frame closure again.
    // The cumulative count includes those passes, so subtract the in-frame count.
    ui.ctx().cumulative_pass_nr() - ui.ctx().output(|output| output.num_completed_passes as u64)
}

fn pointer_button(button: egui::PointerButton) -> Option<PointerButton> {
    match button {
        egui::PointerButton::Primary => Some(PointerButton::Primary),
        egui::PointerButton::Middle => Some(PointerButton::Middle),
        _ => None,
    }
}

fn timeline_key(key: Key) -> Option<TimelineKey> {
    Some(match key {
        Key::Space => TimelineKey::Space,
        Key::Escape => TimelineKey::Escape,
        Key::Delete | Key::Backspace => TimelineKey::Delete,
        Key::Home => TimelineKey::Home,
        Key::End => TimelineKey::End,
        Key::F => TimelineKey::KeyF,
        Key::ArrowLeft => TimelineKey::Left,
        Key::ArrowRight => TimelineKey::Right,
        _ => return None,
    })
}

fn cursor_icon(hint: CursorHint) -> CursorIcon {
    match hint {
        CursorHint::Default => CursorIcon::Default,
        CursorHint::Crosshair => CursorIcon::Crosshair,
        CursorHint::Grab => CursorIcon::Grab,
        CursorHint::Grabbing => CursorIcon::Grabbing,
        CursorHint::ResizeEw => CursorIcon::ResizeHorizontal,
        CursorHint::ResizeNs => CursorIcon::ResizeVertical,
        CursorHint::Move => CursorIcon::Move,
    }
}

/// Shared access to publication and pane-local state. The controlled path always forwards
/// input proposals to the host and remaps the originating pane's selection after edits.
pub(crate) enum EditTarget<'a> {
    Single(&'a mut DopesheetWorkspace),
    Pane {
        host: &'a mut MultiViewHost,
        pane: &'a mut TimelinePaneView,
    },
}

impl EditTarget<'_> {
    pub(crate) fn doc(&self) -> &TimelineDoc {
        match self {
            Self::Single(ws) => ws.doc(),
            Self::Pane { host, .. } => host.doc(),
        }
    }

    pub(crate) fn session(&self) -> &TimelineSession {
        match self {
            Self::Single(ws) => ws.session(),
            Self::Pane { pane, .. } => pane.session(),
        }
    }

    fn session_mut(&mut self) -> &mut TimelineSession {
        match self {
            Self::Single(ws) => ws.session_mut(),
            Self::Pane { pane, .. } => pane.session_mut(),
        }
    }

    pub(crate) fn history(&self) -> &HistoryStack {
        match self {
            Self::Single(ws) => ws.history(),
            Self::Pane { host, .. } => host.history(),
        }
    }

    fn snapshot(&self) -> &TimelineViewSnapshot {
        match self {
            Self::Single(ws) => ws.snapshot(),
            Self::Pane { pane, .. } => pane.snapshot(),
        }
    }

    pub(crate) fn sync(&mut self) -> Result<()> {
        match self {
            Self::Single(ws) => ws.sync_session(),
            Self::Pane { host, pane } => pane.sync_session(host),
        }
    }

    fn set_playback(&mut self, playback: PlaybackController) {
        if let Self::Pane { host, .. } = self {
            host.playback = playback;
        }
        self.session_mut().playback = playback;
    }

    fn input(&mut self, input: TimelineInput) -> PlanResult<InputOutcome> {
        match self {
            Self::Single(ws) => ws.handle_input(input),
            Self::Pane { host, pane } => {
                let mut outcome = pane.handle_input(host, input)?;
                host.apply_input_outcome(pane, &mut outcome)?;
                Ok(outcome)
            }
        }
    }

    fn rebuild(&mut self) -> Result<()> {
        match self {
            Self::Single(ws) => {
                ws.rebuild_snapshot()?;
            }
            Self::Pane { host, pane } => {
                pane.rebuild_snapshot(host)?;
            }
        }
        Ok(())
    }

    pub(crate) fn apply_edit(&mut self, delta: &EditDelta, label: &str) -> Result<()> {
        match self {
            Self::Single(ws) => ws.apply_edit(delta, label),
            Self::Pane { host, pane } => {
                let receipt = host.apply_edit(delta, label)?;
                if !receipt.track_survivor_map.is_empty() {
                    pane.session_mut()
                        .selection
                        .apply_track_survivor_map(&receipt.track_survivor_map);
                }
                pane.sync_session(host)
            }
        }
    }

    pub(crate) fn apply_outcome(&mut self, outcome: EditOutcome, label: &str) -> Result<bool> {
        let Some(delta) = outcome.into_delta() else {
            return Ok(false);
        };
        self.apply_edit(&delta, label)?;
        Ok(true)
    }

    fn history_step(&mut self, undo: bool) -> Result<bool> {
        match self {
            Self::Single(ws) => Ok(if undo { ws.undo()? } else { ws.redo()? }.is_some()),
            Self::Pane { host, pane } => {
                let receipt = if undo { host.undo()? } else { host.redo()? };
                pane.sync_session(host)?;
                Ok(receipt.is_some())
            }
        }
    }

    pub(crate) fn jump_history(&mut self, stamp: DocumentStamp, position: usize) -> Result<bool> {
        stamp.validate(self.doc())?;
        match self {
            Self::Single(ws) => Ok(!ws.jump_history(stamp.head, position)?.is_empty()),
            Self::Pane { host, pane } => {
                let receipts = host.jump_history(stamp.head, position)?;
                pane.sync_session(host)?;
                Ok(!receipts.is_empty())
            }
        }
    }
}

//! The routing page's events (#3497), applied to the state the router
//! reads: the conflict mode and the board's corner rule (the same the keys
//! set), the switches, and the route's own overrides, which a route being
//! drawn takes at once. Nothing here edits the board, so nothing here is an
//! undo step; the route lands as one step as before.

use iced::Task;
use signex_drc_dsl::table::catalog::Domain;
use signex_engine::pcb::draw::{TrackStyle, default_track_width};
use signex_engine::pcb::route::{GlossEffort, RouteDraft};
use signex_engine::pcb::via_types::{ViaTypeKey, via_types};
use signex_types::coord::Unit;
use signex_types::corner::{CornerMode, CornerRule};
use signex_types::format::pcb_layer_token;
use signex_types::net_class::NetClass;
use signex_types::pcb::{PcbBoard, Via};
use signex_types::pcb_layer::{CopperLayer, PcbLayer};

use super::super::router::rule_width;
use super::super::side_by_side::{BusAsk, bus_style};
use super::{RouteField, RouteSection, RouteToggle};
use crate::app::pcb_tools::BoardPlaceTool;
use crate::app::{Message, Signex};
use crate::panels::pcb_primitive_properties::typed_length_mm;
use crate::panels::route_page::{CornerStyle, RoutePageMsg};

impl Signex {
    /// An event of the routing page.
    pub(crate) fn handle_route_page(&mut self, msg: &RoutePageMsg) -> Task<Message> {
        match msg.clone() {
            RoutePageMsg::ConflictMenuToggled => {
                let page = &mut self.interaction_state.route_page;
                page.conflict_menu_open = !page.conflict_menu_open;
            }
            RoutePageMsg::ConflictMenuClosed => {
                self.interaction_state.route_page.conflict_menu_open = false;
            }
            RoutePageMsg::ConflictModePicked(mode) => {
                self.interaction_state.route_page.conflict_menu_open = false;
                self.set_route_mode(mode);
            }
            RoutePageMsg::CornerPicked(style) => self.pick_route_corner(style),
            RoutePageMsg::ToggleSet { toggle, on } => self.set_route_toggle(toggle, on),
            RoutePageMsg::FieldTyped { field, text } => {
                self.interaction_state
                    .route_page
                    .set_draft(field, text, false);
            }
            RoutePageMsg::FieldSubmitted(field) => self.submit_route_field(field),
            RoutePageMsg::FieldReset(field) => self.set_route_override(field, None),
            RoutePageMsg::ViaStylePicked(key) => self.pick_route_via_style(key),
            RoutePageMsg::PreviewHiddenToggled => {
                let page = &mut self.interaction_state.route_page;
                page.preview_hidden = !page.preview_hidden;
            }
            RoutePageMsg::SectionToggled(section) => self.fold_route_section(section),
            RoutePageMsg::RouteAsPairPressed => self.route_as_pair(),
            RoutePageMsg::GlossPicked { pushed, effort } => self.pick_route_gloss(pushed, effort),
            RoutePageMsg::RuleOpened { domain, rule } => return self.open_route_rule(domain, rule),
        }
        Task::none()
    }

    /// Corner Style picked: the board's corner rule from now on, saved as
    /// the keys' pick is (#3495). 45° keeps the 45° bend in hand; an arc
    /// style is not drawn yet and changes nothing.
    pub(crate) fn pick_route_corner(&mut self, style: CornerStyle) {
        let rule = self.interaction_state.board_corner_rule();
        let mode = match style {
            CornerStyle::Ortho90 => CornerMode::Ortho90,
            CornerStyle::Angle45 => match rule.mode {
                CornerMode::Angle45Start | CornerMode::Angle45End => rule.mode,
                _ => CornerRule::BOARD_ROUTING_DEFAULT.mode,
            },
            CornerStyle::AnyAngle => CornerMode::FreeAngle,
            CornerStyle::Arc90 | CornerStyle::Arc45 => return,
        };
        self.set_board_corner_rule(CornerRule { mode, ..rule });
    }

    /// A gloss effort picked: a route being drawn has its glossed copy made
    /// again at once, so the gloss drawn is the one that lands (#3547); a
    /// board changed since the last click still lands it unglossed.
    pub(crate) fn pick_route_gloss(&mut self, pushed: bool, effort: GlossEffort) {
        let gloss = &mut self.interaction_state.route_page.gloss;
        if pushed {
            gloss.pushed = effort;
        } else {
            gloss.route = effort;
        }
        self.refresh_picked_gloss();
        if self.is_routing_board_track() {
            self.refresh_pcb_highlight();
        }
    }

    /// A Behaviour switch set; the route on the pointer is drawn again.
    pub(crate) fn set_route_toggle(&mut self, toggle: RouteToggle, on: bool) {
        self.interaction_state.route_page.toggles.set(toggle, on);
        if self.is_routing_board_track() {
            self.refresh_pcb_highlight();
        }
    }

    /// `toggle_route_clearance` or `toggle_route_length_gauge` (Shift+K,
    /// Shift+L): the switch flips.
    pub(crate) fn flip_route_toggle(&mut self, toggle: RouteToggle) {
        let on = self.interaction_state.route_page.toggles.get(toggle);
        self.set_route_toggle(toggle, !on);
    }

    /// `cycle_route_width` (Alt+W): step the active route width through rule
    /// preferred/min and standard favorite widths (clamped to rule limits),
    /// logging the new width in Messages.
    pub(crate) fn cycle_route_width(&mut self) {
        let Some((path, board)) = self.active_tab_path().zip(self.active_pcb()) else {
            return;
        };
        let default_w = default_track_width(board);
        let mut choices: Vec<f64> = vec![default_w, 0.15, 0.2, 0.25, 0.4, 0.5, 1.0];
        if let Ok((rules, classes)) = self.board_design_rules(&path, board) {
            let net = self
                .own_board_tool()
                .and_then(|s| s.route.map(|r| r.net))
                .unwrap_or(0);
            let layer = self.pcb_active_layer();
            let base = TrackStyle {
                layer,
                width_mm: default_w,
                net,
                end_cap: Default::default(),
            };
            let rule_w = rule_width(board, &classes, &rules, &base);
            choices.insert(0, rule_w);
            for w in &mut choices {
                *w = rule_width(
                    board,
                    &[],
                    &rules,
                    &TrackStyle {
                        width_mm: *w,
                        ..base
                    },
                );
            }
        }
        choices.sort_by(|a, b| a.total_cmp(b));
        choices.dedup_by(|a, b| (*a - *b).abs() < 1e-4);
        if choices.is_empty() {
            return;
        }
        let current = self
            .interaction_state
            .route_page
            .overrides
            .width_mm
            .or_else(|| {
                self.own_board_tool()
                    .and_then(|s| s.route.map(|r| r.width_mm))
            })
            .unwrap_or(default_w);
        let next = choices
            .iter()
            .copied()
            .find(|&w| w > current + 1e-4)
            .unwrap_or(choices[0]);
        self.set_route_override(RouteField::Width, Some(next));
        crate::diagnostics::log_info(format!("Route width: {next:.3} mm"));
    }

    /// `cycle_route_via_style` (Shift+V / Alt+V): cycle the route's via style
    /// through the board's defined via types.
    pub(crate) fn cycle_route_via_style(&mut self) {
        let Some(board) = self.active_pcb() else {
            return;
        };
        let defs = via_types(board);
        if defs.is_empty() {
            return;
        }
        let current = self.interaction_state.route_page.overrides.via_style;
        let idx = current
            .and_then(|k| defs.iter().position(|d| d.key() == k))
            .map_or(0, |i| (i + 1) % defs.len());
        let picked = &defs[idx];
        self.pick_route_via_style(picked.key());
        crate::diagnostics::log_info(format!(
            "Route via style: {:.3} / {:.3} mm",
            picked.diameter, picked.drill
        ));
    }

    /// `cycle_route_gloss` (Shift+G / Alt+G): cycle gloss effort Off -> Weak ->
    /// Strong -> Off.
    pub(crate) fn cycle_route_gloss(&mut self) {
        let cur = self.interaction_state.route_page.gloss.route;
        let next = match cur {
            GlossEffort::Off => GlossEffort::Weak,
            GlossEffort::Weak => GlossEffort::Strong,
            GlossEffort::Strong => GlossEffort::Off,
        };
        self.pick_route_gloss(false, next);
        crate::diagnostics::log_info(format!("Route gloss effort: {}", next.token()));
    }

    fn fold_route_section(&mut self, section: RouteSection) {
        let folded = &mut self.interaction_state.route_page.folded;
        if let Some(at) = folded.iter().position(|s| *s == section) {
            folded.remove(at);
        } else {
            folded.push(section);
        }
    }

    /// Enter in a field: a length above zero overrides the rule for this
    /// route; anything else stays typed, marked refused.
    fn submit_route_field(&mut self, field: RouteField) {
        let Some((text, _)) = self.interaction_state.route_page.draft(field) else {
            return;
        };
        let text = text.to_string();
        match typed_length_mm(&text, Unit::Mm).filter(|mm| mm.is_finite() && *mm > 0.0) {
            Some(mm) => self.set_route_override(field, Some(mm)),
            None => self
                .interaction_state
                .route_page
                .set_draft(field, text, true),
        }
    }

    /// The routing page's settings when they changed since `prefs.json` last
    /// held them, marked as saved. The board's one prefs write
    /// (`save_board_corner`, run by the update tail after every message)
    /// takes them, so the page, the keys and the command are each saved
    /// once.
    pub(crate) fn take_owed_routing_prefs(&mut self) -> Option<super::RoutingPrefs> {
        let page = &mut self.interaction_state.route_page;
        let prefs = page.prefs(self.interaction_state.route_mode);
        if page.saved == prefs {
            return None;
        }
        page.saved = prefs;
        Some(prefs)
    }

    /// Placing goes on after Tab: the page's typed values apply first.
    pub(crate) fn submit_route_page_drafts(&mut self) {
        let fields: Vec<RouteField> = (self.interaction_state.route_page.drafts.iter())
            .map(|(field, _, _)| *field)
            .collect();
        for field in fields {
            self.submit_route_field(field);
        }
    }

    /// Override `field` for this route (`None`: the rule's value again). A
    /// route being drawn goes on with it from its next leg.
    pub(crate) fn set_route_override(&mut self, field: RouteField, value: Option<f64>) {
        let page = &mut self.interaction_state.route_page;
        page.overrides.set(field, value);
        page.drop_draft(field);
        self.restyle_live_route(field);
        self.forget_route_preview();
    }

    /// The Via Style for this route's vias.
    fn pick_route_via_style(&mut self, key: ViaTypeKey) {
        self.interaction_state.route_page.overrides.via_style = Some(key);
        self.forget_route_preview();
    }

    /// The leg on the pointer is routed again with what changed.
    fn forget_route_preview(&mut self) {
        if let Some(router) = self.own_router_mut() {
            router.preview = None;
        }
        self.refresh_pcb_highlight();
    }

    /// A Width or Gap change reaches the route being drawn: a single route's
    /// next leg, a pair's coupled width and gap.
    fn restyle_live_route(&mut self, field: RouteField) {
        if !matches!(field, RouteField::Width | RouteField::Gap) {
            return;
        }
        let Some((board, session)) = self.active_pcb().zip(self.own_board_tool()) else {
            return;
        };
        let Some(router) = session.router.as_ref() else {
            return;
        };
        let classes = self.board_net_classes(&session.path);
        let overrides = self.interaction_state.route_page.overrides;
        let defaults = &self.interaction_state.pcb_tool_defaults;
        let (width, pair_style) = match (&router.bus, session.route) {
            (Some(bus), _) => {
                let nets: Vec<u32> = bus.members.iter().map(|m| m.net).collect();
                let ask = BusAsk {
                    tool: session.tool,
                    nets: &nets,
                    layer: bus.style.layer,
                    width_mm: defaults.track_width_mm.unwrap_or(bus.style.width_mm),
                    overrides,
                };
                let style = bus_style(board, classes, &router.rules, &ask);
                (style.width_mm, Some(style))
            }
            (None, Some(route)) => {
                // A width set here or in the Track form replaces the class's.
                let set = overrides.width_mm.or(defaults.track_width_mm);
                let classes: &[NetClass] = if set.is_some() { &[] } else { classes };
                let base = TrackStyle {
                    width_mm: set.unwrap_or_else(|| default_track_width(board)),
                    ..route
                };
                (rule_width(board, classes, &router.rules, &base), None)
            }
            (None, None) => return,
        };
        if let Some(session) = self.own_board_tool_mut() {
            if let Some(route) = session.route.as_mut() {
                route.width_mm = width;
            }
            let bus = session.router.as_mut().and_then(|r| r.bus.as_mut());
            if let (Some(style), Some(bus)) = (pair_style, bus) {
                bus.style = style;
            }
        }
    }

    /// `via`, a layer change from `from` to `to`, as the page sets it: the
    /// picked Via Style when it joins the two layers (its kind, span and
    /// size), then the overridden diameter and hole. The rules' minimums are
    /// applied after this, by the caller.
    pub(crate) fn page_via(
        &self,
        board: &PcbBoard,
        mut via: Via,
        (from, to): (CopperLayer, CopperLayer),
    ) -> Via {
        let overrides = &self.interaction_state.route_page.overrides;
        let (top, bottom) = (from.min(to), from.max(to));
        let style = overrides.via_style.and_then(|key| {
            via_types(board)
                .into_iter()
                .find(|def| def.key() == key && def.top <= top && def.bottom >= bottom)
        });
        if let Some(def) = style {
            via.via_type = def.kind;
            via.layers = vec![
                pcb_layer_token(PcbLayer::Copper(def.top)),
                pcb_layer_token(PcbLayer::Copper(def.bottom)),
            ];
            via.diameter = def.diameter;
            via.drill = def.drill;
        }
        if let Some(diameter) = overrides.via_diameter_mm {
            via.diameter = diameter;
        }
        if let Some(hole) = overrides.via_hole_mm {
            via.drill = hole;
        }
        via.drill = via.drill.min(via.diameter);
        via
    }

    /// Route as pair: the diff-pair route tool from the route's start point.
    /// The single route's legs not landed yet are dropped; the pair is
    /// routed from the start.
    pub(crate) fn route_as_pair(&mut self) {
        let Some(session) = self.own_board_tool() else {
            return;
        };
        if session.tool != BoardPlaceTool::InteractiveRouting {
            return;
        }
        let start = session.points.first().copied();
        let dropped = session.router.as_ref().map_or(0, |r| r.draft.tracks.len());
        if let Some(router) = self.own_router_mut() {
            router.draft = RouteDraft::default();
            router.bump_draft();
            router.joined.clear();
            router.joined_lines.clear();
        }
        if dropped > 0 {
            crate::diagnostics::log_info(format!(
                "Route as pair: dropped {dropped} uncommitted single-ended segment(s)"
            ));
        }
        self.arm_board_tool(BoardPlaceTool::DiffPairRouting);
        if let Some(start) = start {
            self.bus_route_clicked(BoardPlaceTool::DiffPairRouting, start);
        }
        self.refresh_pcb_highlight();
    }

    /// A rule card's arrow: the board's project's Rules tab on the rule.
    fn open_route_rule(&mut self, domain: Domain, rule: Option<String>) -> Task<Message> {
        let Some(project_id) = self.rules_project_for(None) else {
            return Task::none();
        };
        // A window cannot open a tab inside its swap: the main window does.
        if self.interaction_state.acting_window.is_some() {
            let open = crate::app::RulesTabMsg::OpenedAt {
                project_id,
                domain,
                rule,
            };
            return Task::done(Message::Project(crate::app::ProjectMsg::Rules(open)));
        }
        self.open_rules_on(project_id, domain, rule)
    }
}

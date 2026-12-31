// SPDX-License-Identifier: MPL-2.0
// NitroSharp legacy Graphics/Choice.cs + Entity.cs, 36701328 (MIT).
// Shared widgets own touch/pointer capture, focus and activation receipts.
use super::*;
use crysirror_scene::{layer::LayerSpec, projection::HierarchyFrame, ui::WidgetInteraction};
pub(super) const STATES: [&str; 4] = ["MouseUsual", "MouseOver", "MouseClick", "MouseLeave"];
#[derive(Clone, Copy, PartialEq)]
pub(super) struct ChoiceWidgetState {
    rect: [f32; 4],
    z: i32,
    visible: bool,
    enabled: bool,
}
#[derive(Default)]
pub(super) struct Choice {
    pub widget: bool,
    pub state: u8,
    pub activation: u32,
    pub pending_activation: Option<u64>,
    pub next: [Option<u32>; 4],
    pub disabled: bool,
    pub last_widget: Option<ChoiceWidgetState>,
}
impl N2SystemVm {
    pub(super) fn choice_owner(&self, mut id: u32) -> Option<u32> {
        for _ in 0..128 {
            if self.choices.contains_key(&id) {
                return Some(id);
            }
            id = self.entities.nodes.get(&id)?.parent?;
        }
        None
    }
    pub(super) fn create_choice(
        &mut self,
        host: &mut dyn HostServices,
        current: u32,
        path: &str,
    ) -> Result<()> {
        let id = self.create(host, current, path, Kind::Name, [0.; 2])?;
        for name in STATES {
            let child = self
                .entities
                .add(name.into(), Some(id), Kind::Name, [0.; 2])?;
            let mut op = self.entity_group(child)?;
            op["layer"]["visible"] = json!(name == "MouseUsual" || name == "MouseLeave");
            self.submit(host, vec![op], vec![])?;
        }
        self.choices.insert(id, Choice::default());
        Ok(())
    }
    fn state_visuals(&self, id: u32, state_name: &str) -> Vec<(u32, &str)> {
        let Some(group) = self.entities.child(id, state_name) else {
            return Vec::new();
        };
        self.entities
            .nodes
            .values()
            .filter(|e| e.parent == Some(group) && matches!(e.kind, Kind::Visual))
            .map(|e| (e.id, e.name.as_str()))
            .collect()
    }
    fn pick_hitbox(visuals: &[(u32, &str)]) -> Option<u32> {
        if visuals.is_empty() {
            return None;
        }
        // Prefer an explicit hitbox visual (e.g. `hit`, `*_hit`, `*0`, `*０`)
        // when `MouseUsual` contains both a hitbox and a display texture.
        if let Some((id, _)) = visuals.iter().find(|(_, name)| {
            let lower = name.to_ascii_lowercase();
            lower == "hit" || lower.ends_with("hit")
        }) {
            return Some(*id);
        }
        if let Some((id, _)) = visuals
            .iter()
            .find(|(_, name)| name.ends_with('0') || name.ends_with('０'))
        {
            return Some(*id);
        }
        Some(visuals[0].0)
    }
    fn usual(&self, id: u32) -> Option<(u32, Vec<u32>)> {
        for state_name in ["MouseUsual", "MouseOver", "MouseClick"] {
            let visuals = self.state_visuals(id, state_name);
            if let Some(hit) = Self::pick_hitbox(&visuals) {
                let mut priority_peers: Vec<u32> = visuals.into_iter().map(|(vid, _)| vid).collect();
                if state_name == "MouseUsual" {
                    for (vid, _) in self.state_visuals(id, "MouseOver") {
                        priority_peers.push(vid);
                    }
                }
                return Some((hit, priority_peers));
            }
        }
        None
    }
    fn canvas_rect(
        &self,
        host: &mut dyn HostServices,
        choice_id: u32,
        visual_id: u32,
        priority_peers: &[u32],
    ) -> Result<Option<([f32; 4], i32, bool)>> {
        let layer: LayerSpec = serde_json::from_value(self.layer(host, visual_id)?)?;
        let mut ancestors = Vec::new();
        let mut parent = layer.parent;
        while let Some(pid) = parent {
            ensure!(ancestors.len() < 128, "N2System UI parent depth");
            let ancestor: LayerSpec = serde_json::from_value(self.layer(host, pid)?)?;
            parent = ancestor.parent;
            ancestors.push(ancestor);
        }
        // Native N2System scripts routinely call `Request(".../MouseUsual/hit", Erase)`
        // to keep hitbox images undrawn while still clickable. Visibility of the
        // choice widget therefore depends on the choice entity itself and its
        // ancestors, not on the hitbox visual or `MouseUsual` state group.
        let mut reached_choice = false;
        let mut visible = true;
        for ancestor in &ancestors {
            if ancestor.id == choice_id {
                reached_choice = true;
            }
            if reached_choice {
                visible &= ancestor.visible;
            }
        }
        let mut hierarchy = HierarchyFrame::default();
        for parent in ancestors.iter().rev() {
            hierarchy.push(&parent.transform, [parent.rect[0], parent.rect[1]])?;
        }
        let Some(quad) = hierarchy.quad(
            &layer.transform,
            [layer.rect[0], layer.rect[1]],
            [0., 0., layer.rect[2], layer.rect[3]],
            self.config.canvas.map(|n| n as f32),
        ) else {
            return Ok(None);
        };
        let min = [
            quad.iter().map(|p| p[0]).fold(f32::INFINITY, f32::min),
            quad.iter().map(|p| p[1]).fold(f32::INFINITY, f32::min),
        ];
        let max = [
            quad.iter().map(|p| p[0]).fold(f32::NEG_INFINITY, f32::max),
            quad.iter().map(|p| p[1]).fold(f32::NEG_INFINITY, f32::max),
        ];
        let width = max[0] - min[0];
        let height = max[1] - min[1];
        if !(width > 0. && height > 0.) {
            return Ok(None);
        }
        let mut z = layer.order[0];
        for &peer in priority_peers {
            if peer != visual_id {
                if let Ok(peer_layer) = self.layer(host, peer) {
                    if let Some(order) = peer_layer["order"][0].as_i64() {
                        z = z.max(order as i32);
                    }
                }
            }
        }
        Ok(Some(([min[0], min[1], width, height], z, visible)))
    }
    pub(super) fn refresh_choices(&mut self, host: &mut dyn HostServices) -> Result<()> {
        let ids: Vec<_> = self.choices.keys().copied().collect();
        let mut ui = Vec::new();
        for &id in &ids {
            let masked_by_interrupt = self.interrupt.is_some() && !self.is_interrupt_entity(id);
            let geometry = if masked_by_interrupt {
                None
            } else if let Some((visual, peers)) = self.usual(id) {
                self.canvas_rect(host, id, visual, &peers)?
            } else {
                None
            };
            let enabled = !masked_by_interrupt && !self.choices[&id].disabled;
            let widget = self.choices[&id].widget;
            let prev = self.choices[&id].last_widget;
            if let Some((rect, z, visible)) = geometry {
                let next_state = ChoiceWidgetState {
                    rect,
                    z,
                    visible,
                    enabled,
                };
                if !widget {
                    ui.push(json!({"op":"put","widget":{"id":id,"rect":rect,"kind":"button","z":z,"visible":visible,
                        "enabled":enabled,
                        "interaction_only":true,"activate_on_press":true,"keyboard_navigation":false,"focus_follows_pointer":true}}));
                    // Suppress initial auto-focus so choices render in `MouseUsual`
                    // until the pointer hovers or keyboard navigation selects them.
                    ui.push(json!({"op":"blur","id":id}));
                    let choice = self.choices.get_mut(&id).unwrap();
                    choice.widget = true;
                    choice.last_widget = Some(next_state);
                } else if prev != Some(next_state) {
                    if prev.is_some_and(|p| p.z != z) {
                        ui.push(json!({"op":"put","widget":{"id":id,"rect":rect,"kind":"button","z":z,"visible":visible,
                            "enabled":enabled,
                            "interaction_only":true,"activate_on_press":true,"keyboard_navigation":false,"focus_follows_pointer":true}}));
                    } else {
                        if prev.is_none_or(|p| p.rect != rect) {
                            ui.push(json!({"op":"set_rect","id":id,"rect":rect}));
                        }
                        if prev.is_none_or(|p| p.visible != visible) {
                            ui.push(json!({"op":"set_visible","id":id,"visible":visible}));
                        }
                        if prev.is_none_or(|p| p.enabled != enabled) {
                            ui.push(json!({"op":"set_enabled","id":id,"enabled":enabled}));
                        }
                    }
                    self.choices.get_mut(&id).unwrap().last_widget = Some(next_state);
                }
            } else if widget && prev.is_none_or(|p| p.visible) {
                ui.push(json!({"op":"set_visible","id":id,"visible":false}));
                if let Some(last) = self.choices.get_mut(&id).unwrap().last_widget.as_mut() {
                    last.visible = false;
                }
            }
        }
        if !ui.is_empty() {
            self.submit(host, vec![], ui)?;
        }
        // Latch widget activations every tick so clicks that land while a
        // `select` loop is momentarily parked on an async call (e.g.
        // `LockVideo(true)` or `ExistSave(...)`) are not dropped on the next tick.
        for &id in &ids {
            let Some(choice) = self.choices.get(&id) else {
                continue;
            };
            let masked_by_interrupt = self.interrupt.is_some() && !self.is_interrupt_entity(id);
            if !choice.widget || choice.disabled || masked_by_interrupt {
                if let Some(c) = self.choices.get_mut(&id) {
                    c.pending_activation = None;
                }
                continue;
            }
            if let Ok(bytes) = host.query_engine(self.client, EngineQuery::UiInteraction(id))
                && let Ok(interaction) = serde_json::from_slice::<WidgetInteraction>(&bytes)
                && interaction.activated
                && interaction.activation_serial != self.choices[&id].activation
            {
                let choice = self.choices.get_mut(&id).unwrap();
                choice.activation = interaction.activation_serial;
                if self.skip_cancel_frame != Some(self.frame) {
                    choice.pending_activation = Some(self.frame);
                } else {
                    choice.pending_activation = None;
                }
            }
        }
        Ok(())
    }
    pub(super) fn choice_input(
        &mut self,
        host: &mut dyn HostServices,
        current: u32,
        query: &str,
        input: &InputFrame,
    ) -> Result<bool> {
        let Some(id) = self
            .query(current, query)?
            .into_iter()
            .find_map(|id| self.choice_owner(id))
        else {
            return Ok(false);
        };
        if !self.choices[&id].widget || self.choices[&id].disabled {
            return Ok(false);
        }
        let interaction: WidgetInteraction = serde_json::from_slice(
            &host.query_engine(self.client, EngineQuery::UiInteraction(id))?,
        )?;
        if interaction.focused {
            let direction = [buttons::LEFT, buttons::UP, buttons::RIGHT, buttons::DOWN]
                .iter()
                .position(|button| input.buttons_pressed & button != 0);
            if let Some(target) = direction
                .and_then(|axis| self.choices[&id].next[axis])
                .filter(|target| {
                    self.choices
                        .get(target)
                        .is_some_and(|c| c.widget && !c.disabled)
                })
            {
                self.submit(host, vec![], vec![json!({"op":"focus","id":target})])?;
            }
        }
        let latched = self
            .choices
            .get_mut(&id)
            .unwrap()
            .pending_activation
            .take()
            .is_some_and(|frame| self.frame.saturating_sub(frame) <= 30);
        let live_activated =
            interaction.activated && interaction.activation_serial != self.choices[&id].activation;
        if live_activated {
            self.choices.get_mut(&id).unwrap().activation = interaction.activation_serial;
        }
        if self.skip_cancel_frame == Some(self.frame) {
            return Ok(false);
        }
        let activated = latched || live_activated;
        let next = if interaction.pressed || activated {
            2
        } else if interaction.hovered || interaction.focused {
            1
        } else {
            0
        };
        let old = self.choices[&id].state;
        if next != old {
            self.choices.get_mut(&id).unwrap().state = next;
            let mut layers = Vec::new();
            for (index, name) in STATES[..3].iter().enumerate() {
                if let Some(group) = self.entities.child(id, name) {
                    let active = index == next as usize;
                    let duration = if next == 2 || index == 2 { 0 } else { 200 };
                    layers.push(json!({"op":"set_visible","id":group,"visible":true}));
                    layers.push(json!({"op":"begin_motion","id":group,"track":{"property":"opacity","to":if active{255}else{0},"duration":duration}}));
                    // Native N2System scripts routinely initialize all choice visuals
                    // with `Fade("*/*/*", 0, 0)` and rely on MouseOver/MouseClick entry
                    // to fade those state children to full opacity without modifying
                    // `visible` (so `Request(..., Erase)` hitboxes remain undrawn).
                    if active && index != 0 {
                        for child in self.entities.subtree(group) {
                            if child != group
                                && matches!(self.entities.nodes[&child].kind, Kind::Visual)
                            {
                                layers.push(json!({"op":"begin_motion","id":child,"track":{"property":"opacity","to":255,"duration":duration}}));
                            }
                        }
                    }
                }
            }
            self.submit(host, layers, vec![])?;
            for (name, restart) in [("MouseOver", next == 1), ("MouseLeave", next == 0)] {
                if let Some(group) = self.entities.child(id, name) {
                    let children: Vec<_> = self
                        .entities
                        .nodes
                        .values()
                        .filter(|e| e.parent == Some(group) && matches!(e.kind, Kind::Thread))
                        .map(|e| e.id)
                        .collect();
                    for child in children {
                        if let Some(execution) = self.threads.get_mut(&child) {
                            if restart {
                                let entry = execution.entry.clone();
                                execution.thread = self.machine.start(
                                    &entry.module,
                                    Some(&entry.routine),
                                    execution.thread.name.clone(),
                                )?;
                                execution.enabled = true;
                                execution.wait = Wait::None;
                            } else {
                                execution.enabled = false;
                            }
                        }
                    }
                }
            }
        }
        Ok(activated)
    }
    pub(super) fn end_selection(&mut self, host: &mut dyn HostServices) -> Result<()> {
        for choice in self.choices.values_mut() {
            choice.pending_activation = None;
        }
        let ui = self
            .choices
            .iter()
            .filter(|(_, c)| c.widget)
            .map(|(id, _)| json!({"op":"blur","id":id}))
            .collect();
        self.submit(host, vec![], ui)
    }
}

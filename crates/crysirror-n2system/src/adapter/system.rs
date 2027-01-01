// SPDX-License-Identifier: MPL-2.0
//! Native system requests retain a completion receipt across owner ticks.
//! DateTime/String/Random argument policy follows NitroSharp 77a93db4 (MIT).
//! Windows Message button values follow the shipped NSS comparisons, rather
//! than Win32's unrelated IDYES/IDNO values.
use super::*;
use crysirror_core::service::{CivilTimeState, SessionSeedSource, SessionSeedState};
use crysirror_scene::ui::dialog::{DialogButton, DialogSpec};
use std::sync::LazyLock;

static KEYDOWN_VARS: LazyLock<Vec<(String, u64)>> = LazyLock::new(|| {
    buttons::NAMES
        .iter()
        .map(|&(name, mask)| (format!("SYSTEM_keydown_{name}"), mask))
        .collect()
});

const SOUND_MIX_GROUPS: [(&str, &str, &str); 3] = [
    ("n2system-BGM", "SYSTEM_sound_bgm", "SYSTEM_sound_volume_bgm"),
    ("n2system-SE", "SYSTEM_sound_se", "SYSTEM_sound_volume_se"),
    (
        "n2system-Voice",
        "SYSTEM_sound_voice",
        "SYSTEM_sound_volume_voice",
    ),
];

impl N2SystemVm {
    pub(super) fn update_native_system(
        &mut self,
        host: &mut dyn HostServices,
        input: &InputFrame,
    ) -> Result<()> {
        if let Some((id, _)) = self.native_dialog {
            let events: Vec<crysirror_scene::ui::UiEvent> = serde_json::from_slice(
                &host.query_engine(self.client, EngineQuery::DialogEvents)?,
            )?;
            for event in events {
                ensure!(
                    event.widget.owner == self.client.0
                        && event.widget.id == id
                        && event.kind == "dialog_result",
                    "N2System unexpected message completion"
                );
                ensure!(
                    matches!(event.value, 1. | 2. | 3. | 4.),
                    "N2System message result"
                );
                self.native_dialog_results.insert(id, event.value as u32);
                self.native_dialog = None;
            }
        }
        // Native keydown variables are press edges, not held-key states
        // (reference InputSnapshot.IsKeyDown / InputContext.Update).
        for (name, mask) in [
            ("SYSTEM_r_button_down", buttons::MOUSE_RIGHT),
            ("SYSTEM_l_button_down", buttons::MOUSE_LEFT),
            ("SYSTEM_keydown_enter", buttons::ENTER),
            ("SYSTEM_keydown_esc", buttons::ESCAPE),
        ] {
            let pressed = Value::Boolean(input.buttons_pressed & mask != 0);
            if let Some(slot) = self.machine.variables.get_mut(name) {
                *slot = pressed;
            } else {
                self.machine.variables.insert(name.into(), pressed);
            }
        }
        for (name, mask) in KEYDOWN_VARS.iter() {
            let pressed = Value::Boolean(input.buttons_pressed & *mask != 0);
            if let Some(slot) = self.machine.variables.get_mut(name.as_str()) {
                *slot = pressed;
            } else {
                self.machine.variables.insert(name.clone(), pressed);
            }
        }
        // Hideable backgrounds and dialogue pages share the native text-erase
        // switch. Retain which visible nodes this switch hid so unrelated
        // hidden layers are not revealed when text returns.
        let erased = self
            .machine
            .variables
            .get("SYSTEM_text_erase")
            .map(Value::truth)
            .transpose()?
            .unwrap_or(false);
        let mut visibility = Vec::new();
        if erased {
            let ids = self
                .entities
                .nodes
                .values()
                .filter(|e| e.hideable || self.pages.contains_key(&e.id))
                .map(|e| e.id)
                .collect::<Vec<_>>();
            for id in ids {
                if !self.hidden_for_text.contains(&id) && self.layer(host, id)?["visible"] == true {
                    visibility.push(json!({"op":"set_visible","id":id,"visible":false}));
                    self.hidden_for_text.insert(id);
                }
            }
        } else {
            for id in std::mem::take(&mut self.hidden_for_text) {
                if self.entities.nodes.contains_key(&id) {
                    visibility.push(json!({"op":"set_visible","id":id,"visible":true}));
                }
            }
        }
        self.submit(host, visibility, vec![])?;
        if let Some(value) = self.machine.flags.get("SYSTEM_window_full") {
            let full = value.truth()?;
            if self.fullscreen != Some(full) {
                self.submit(
                    host,
                    vec![],
                    vec![json!({"op":"set_fullscreen","enabled":full})],
                )?;
                self.fullscreen = Some(full);
            }
        }
        for (group, enable_flag, volume_flag) in SOUND_MIX_GROUPS {
            let enabled = self
                .machine
                .flags
                .get(enable_flag)
                .map(Value::truth)
                .transpose()?
                .unwrap_or(true);
            let gain = self
                .machine
                .flags
                .get(volume_flag)
                .map(Value::number)
                .transpose()?
                .unwrap_or(1000.)
                / 1000.;
            let settings = crysirror_core::service::AudioMixGroupSettings {
                gain: gain.clamp(0., 4.),
                muted: !enabled,
                ..Default::default()
            };
            if host
                .audio_mix_group(self.client, group)?
                .is_none_or(|g| g.settings != settings)
            {
                host.submit_audio(
                    self.client,
                    AudioRequest::SetMixGroup {
                        name: group.into(),
                        settings,
                        fade_ms: 0.,
                    },
                )?;
            }
        }
        if let Some(id) = self.interrupt {
            if self
                .threads
                .get(&id)
                .is_none_or(|state| state.thread.halted)
            {
                if self.entities.nodes.contains_key(&id) {
                    self.destroy(host, id)?;
                }
                for root in std::mem::take(&mut self.interrupt_roots) {
                    if self.entities.nodes.contains_key(&root) {
                        self.destroy(host, root)?;
                    }
                }
                self.interrupt = None;
            }
        }
        if let Some((path, task)) = &mut self.shortcut_job {
            if let Some(modules) = task.try_take()? {
                let path = path.clone();
                for (name, module) in modules {
                    self.machine.insert(&name, module)?;
                }
                self.shortcut_job = None;
                self.start_shortcut(host, &path)?;
            }
        }
        let rclick_consumed = if input.buttons_pressed & buttons::MOUSE_RIGHT != 0
            && self.native_dialog.is_none()
        {
            self.legacy_menu_right_click_cancel()?
        } else {
            false
        };
        let menu_locked = self
            .machine
            .variables
            .get("SYSTEM_menu_lock")
            .map(Value::truth)
            .transpose()?
            .unwrap_or(false);
        if !menu_locked
            && self.interrupt.is_none()
            && self.shortcut_job.is_none()
            && self.native_dialog.is_none()
        {
            if !rclick_consumed && input.buttons_pressed & buttons::MOUSE_RIGHT != 0 {
                if self.text_switch("SYSTEM_text_erase", false)? {
                    self.machine
                        .variables
                        .insert("SYSTEM_text_erase".into(), Value::Boolean(false));
                } else {
                    self.trigger_shortcut(host, "m")?;
                }
            } else if let Some(path) = self
                .shortcuts
                .iter()
                .find(|(mask, _)| input.buttons_pressed & **mask != 0)
                .map(|(_, path)| path.clone())
            {
                let module = vm::module_name(path.split("->").next().unwrap())?;
                if self.machine.modules.contains_key(&module) {
                    self.start_shortcut(host, &path)?;
                } else {
                    let storage = self.storage.as_ref().unwrap().clone();
                    let catalog = self.catalog.as_ref().unwrap().clone();
                    let config = self.config.clone();
                    let existing = self.machine.modules.keys().cloned().collect();
                    let prefetch = self.module_prefetch_span(&module);
                    let task = self.pool.as_ref().unwrap().spawn_with_prefetch(
                        prefetch,
                        move |cancel| {
                            resource::modules(
                                storage,
                                catalog,
                                &config.script_root,
                                &module,
                                &config.encoding,
                                existing,
                                &cancel,
                            )
                        },
                    )?;
                    self.shortcut_job = Some((path, task));
                }
            } else if input.buttons_pressed & buttons::KEY_A != 0
                && !self.text_switch("SYSTEM_text_auto_lock", false)?
            {
                // Older N2System scripts (e.g. without SetShortcut("A", ...))
                // rely on the engine's built-in A key toggle for $SYSTEM_text_auto.
                let next = !self.text_switch("SYSTEM_text_auto", false)?;
                self.machine
                    .variables
                    .insert("SYSTEM_text_auto".into(), Value::Boolean(next));
                if next {
                    self.machine
                        .variables
                        .insert("SYSTEM_text_erase".into(), Value::Boolean(false));
                }
            }
        }
        Ok(())
    }

    fn legacy_menu_right_click_cancel(&mut self) -> Result<bool> {
        // Older N2System menu scripts (`sys_menu`/`sys_save`/`sys_load`/
        // `sys_config`/`sys_backlog`) omit `$SYSTEM_r_button_down` checks and
        // rely on the engine clearing their active `SYSTEM_*_enable` flag when
        // right-clicked inside their `select` loop. Only apply this when the
        // active `select` routine does NOT read `$SYSTEM_r_button_down`, so
        // newer scripts (including nested overwrite/save dialogs) keep full
        // script-side control over right-click.
        const MENU_FLAGS: [&str; 6] = [
            "SYSTEM_menu_close_enable",
            "SYSTEM_menu_save_enable",
            "SYSTEM_menu_load_enable",
            "SYSTEM_menu_config_enable",
            "SYSTEM_backlog_enable",
            "SYSTEM_menu_enable",
        ];
        let candidate_ids: Vec<u32> = if let Some(id) = self.interrupt {
            self.threads
                .iter()
                .filter(|(_, s)| s.interrupt && s.enabled && !s.thread.halted)
                .map(|(&tid, _)| tid)
                .chain(std::iter::once(id))
                .collect()
        } else {
            self.threads
                .iter()
                .filter(|(_, s)| {
                    s.enabled && !s.thread.halted && matches!(s.wait, Wait::Frame(_))
                })
                .map(|(&tid, _)| tid)
                .collect()
        };
        for tid in candidate_ids {
            let Some(state) = self.threads.get(&tid) else {
                continue;
            };
            if !matches!(state.wait, Wait::Frame(_)) {
                continue;
            }
            let Some(frame) = state.thread.frames.last() else {
                continue;
            };
            let Some(code) = self
                .machine
                .modules
                .get(&frame.module)
                .and_then(|m| m.routines.get(&frame.routine))
            else {
                continue;
            };
            let reads_r_button = code.instructions.iter().any(|op| {
                matches!(
                    op,
                    crate::program::Instruction::Load(n, _)
                        if !n.flag && n.text == "SYSTEM_r_button_down"
                )
            });
            if reads_r_button {
                continue;
            }
            for flag_name in MENU_FLAGS {
                let reads_flag = code.instructions.iter().any(|op| {
                    matches!(
                        op,
                        crate::program::Instruction::Load(n, _)
                            if !n.flag && n.text == flag_name
                    )
                });
                if !reads_flag {
                    continue;
                }
                let active = self
                    .machine
                    .variables
                    .get(flag_name)
                    .map(Value::truth)
                    .transpose()?
                    .unwrap_or(false);
                if active {
                    self.machine
                        .variables
                        .insert(flag_name.into(), Value::Boolean(false));
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn normalize_shortcut_key(raw: &str) -> String {
        let lower = raw.trim().to_ascii_lowercase();
        if lower == "esc" {
            "escape".into()
        } else {
            lower
        }
    }

    pub(super) fn trigger_shortcut(
        &mut self,
        host: &mut dyn HostServices,
        key: &str,
    ) -> Result<()> {
        let lower = Self::normalize_shortcut_key(key);
        let path = self.named_shortcuts.get(&lower).cloned().or_else(|| {
            buttons::NAMES
                .iter()
                .find(|(name, _)| *name == lower)
                .and_then(|(_, mask)| self.shortcuts.get(mask).cloned())
        });
        if let Some(path) = path {
            let module = vm::module_name(path.split("->").next().unwrap())?;
            if self.machine.modules.contains_key(&module) {
                self.start_shortcut(host, &path)?;
            } else if self.shortcut_job.is_none() {
                let storage = self.storage.as_ref().unwrap().clone();
                let catalog = self.catalog.as_ref().unwrap().clone();
                let config = self.config.clone();
                let existing = self.machine.modules.keys().cloned().collect();
                let prefetch = self.module_prefetch_span(&module);
                let task = self.pool.as_ref().unwrap().spawn_with_prefetch(
                    prefetch,
                    move |cancel| {
                        resource::modules(
                            storage,
                            catalog,
                            &config.script_root,
                            &module,
                            &config.encoding,
                            existing,
                            &cancel,
                        )
                    },
                )?;
                self.shortcut_job = Some((path, task));
            }
        }
        Ok(())
    }

    fn start_shortcut(&mut self, host: &mut dyn HostServices, path: &str) -> Result<()> {
        ensure!(
            self.threads.len() < 255,
            "N2System interrupt thread capacity"
        );
        let (module, routine) = path
            .split_once("->")
            .map_or((path, None), |(m, r)| (m, Some(r)));
        let thread = self.machine.start(module, routine, "shortcut".into())?;
        let id = self.entities.root("shortcut".into())?;
        self.submit(host, vec![self.entity_group(id)?], vec![])?;
        let mut execution = Execution::new(thread);
        execution.interrupt = true;
        self.threads.insert(id, execution);
        self.interrupt = Some(id);
        // Consume the triggering press edge so an already-cached interrupt
        // script does not observe the opening right-click/Esc on tick 0 and
        // immediately self-dismiss.
        for name in [
            "SYSTEM_r_button_down",
            "SYSTEM_l_button_down",
            "SYSTEM_keydown_enter",
            "SYSTEM_keydown_esc",
        ] {
            self.machine
                .variables
                .insert(name.into(), Value::Boolean(false));
        }
        Ok(())
    }

    pub(super) fn native_system(
        &mut self,
        host: &mut dyn HostServices,
        current: u32,
        state: &mut Execution,
        args: &Arguments<'_>,
        call: &Call,
    ) -> Result<bool> {
        let result = match call.function {
            Builtin::System => {
                use crysirror_core::service::{
                    DesktopRequest, DesktopRequestState, DesktopResponse,
                };
                // Original trial 415E70: only exact uppercase OPEN: is active;
                // other commands explicitly do nothing. Optional operands are
                // ignored for URLs. Arbitrary executable launch is not an
                // authority provided by the portable host's OpenUrl capability.
                if state.desktop.is_none() {
                    let command = args.string(0)?;
                    let Some(url) = command.strip_prefix("OPEN:") else {
                        self.machine.complete(&mut state.thread, Value::Null)?;
                        return Ok(true);
                    };
                    let request = DesktopRequest::OpenUrl {
                        url: url.to_owned(),
                    };
                    if let Err(err) = request.validate() {
                        log::warn!("N2System System OPEN rejected URL {url:?}: {err:#}");
                        self.machine.complete(&mut state.thread, Value::Null)?;
                        return Ok(true);
                    }
                    state.desktop = Some(host.begin_desktop_request(self.client, request)?);
                }
                match state.desktop.as_mut().unwrap().poll()? {
                    DesktopRequestState::Pending => return Ok(false),
                    DesktopRequestState::Ready(DesktopResponse::Opened) => state.desktop = None,
                    DesktopRequestState::Ready(_) => {
                        bail!("N2System System OPEN returned an unrelated host response")
                    }
                }
                Value::Null
            }
            Builtin::KickShortcut => {
                let key = args.string(0)?;
                self.trigger_shortcut(host, &key)?;
                Value::Null
            }
            Builtin::SetShortcut => {
                let key = Self::normalize_shortcut_key(&args.string(0)?);
                let path = args.string(1)?;
                if !path.is_empty() {
                    vm::module_name(path.split("->").next().unwrap())?;
                }
                if path.is_empty() {
                    self.named_shortcuts.remove(&key);
                } else {
                    self.named_shortcuts.insert(key.clone(), path.clone());
                }
                if let Some(mask) = buttons::NAMES
                    .iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, mask)| *mask)
                {
                    if path.is_empty() {
                        self.shortcuts.remove(&mask);
                    } else {
                        self.shortcuts.insert(mask, path);
                    }
                } else if !path.is_empty() {
                    // InputFrame's 64-bit button mask does not carry every ASCII letter
                    // (e.g. `p`, `g`, `o`, `x`); retain named_shortcuts for KickShortcut
                    // and never crash the VM on an unmapped key.
                    log::warn!(
                        "N2System SetShortcut key {key:?} has no host button bit; keyboard trigger skipped"
                    );
                }
                Value::Null
            }
            Builtin::IsInterrupt => Value::Boolean(state.interrupt),
            // This asks for the original Direct3D HAL, not whether an unrelated
            // graphics API is accelerated. Portable hosts expose no D3D HAL.
            Builtin::EnableDirect3DHAL => Value::Boolean(false),
            Builtin::LockVideo => {
                const HOLD: u32 = 0x7fff_0001;
                if args.truth(0)? {
                    self.video_locked = true;
                } else {
                    self.video_locked = false;
                    self.video_capture = None;
                    if let Some(path) = self.video_hold.take() {
                        self.submit(host, vec![json!({"op":"remove","id":HOLD})], vec![])?;
                        host.release_image_resource(self.client, &path)?;
                    }
                }
                Value::Null
            }
            Builtin::Message => {
                if let Some(id) = state.dialog {
                    let Some(result) = self.native_dialog_results.remove(&id) else {
                        return Ok(false);
                    };
                    state.dialog = None;
                    Value::Number(result as f32)
                } else {
                    if self.native_dialog.is_some() {
                        return Ok(false);
                    }
                    let kind = if args.len() > 2 {
                        args.string(2)?.trim().to_ascii_uppercase()
                    } else {
                        String::new()
                    };
                    let buttons: &[(&str, u32)] = match kind.as_str() {
                        "" | "OK" => &[("OK", 1)],
                        "YESNO" => &[("Yes", 2), ("No", 3)],
                        "OKCANCEL" => &[("OK", 1), ("Cancel", 4)],
                        "YESNOCANCEL" | "YESNOCANCE" => &[("Yes", 2), ("No", 3), ("Cancel", 4)],
                        other => {
                            log::warn!("N2System Message unknown button profile {other:?}; falling back to OK");
                            &[("OK", 1)]
                        }
                    };
                    let raw_title = args.string(0)?;
                    let raw_message = args.string(1)?;
                    let title = self
                        .translate_plain(&raw_title)
                        .unwrap_or(raw_title);
                    let message = self
                        .translate_plain(&raw_message)
                        .unwrap_or(raw_message);
                    let dialog = DialogSpec {
                        id: 1,
                        title,
                        message,
                        buttons: buttons
                            .iter()
                            .map(|(label, id)| DialogButton {
                                id: *id,
                                label: (*label).into(),
                            })
                            .collect(),
                        default: buttons[0].1,
                        cancel: Some(buttons.last().unwrap().1),
                        font: self.style.font.clone(),
                        text_size: self.style.size.clamp(8, 128),
                    };
                    dialog.validate()?;
                    self.submit(
                        host,
                        vec![],
                        vec![json!({"op":"open_dialog","dialog":dialog})],
                    )?;
                    self.native_dialog = Some((1, current));
                    state.dialog = Some(1);
                    return Ok(false);
                }
            }
            Builtin::DateTime => {
                let references = (0..6)
                    .map(|i| args.reference(i).cloned())
                    .collect::<Result<Vec<_>>>()?;
                if state.civil.is_none() {
                    state.civil = Some(host.begin_civil_time(self.client)?);
                }
                match state.civil.as_mut().unwrap().poll()? {
                    CivilTimeState::Pending => return Ok(false),
                    CivilTimeState::Failed(error) => bail!("N2System civil clock: {error}"),
                    CivilTimeState::Ready(time) => {
                        ensure!(time.client == self.client, "N2System civil clock owner");
                        let values = [
                            time.year,
                            time.month.into(),
                            time.day.into(),
                            time.hour.into(),
                            time.minute.into(),
                            time.second.into(),
                        ];
                        for (reference, value) in references.iter().zip(values) {
                            self.machine
                                .assign(reference, Value::Number(value as f32))?;
                        }
                        state.civil = None;
                        Value::Null
                    }
                }
            }
            Builtin::Random => {
                let max = args.integer(0)?;
                ensure!(max >= 0, "N2System negative random upper bound");
                if max == 0 {
                    Value::Number(0.)
                } else {
                    if self.rng.is_none() {
                        if self.seed.is_none() {
                            self.seed = Some(host.begin_session_seed(
                                self.client,
                                SessionSeedSource::Os { words: 1 },
                            )?);
                        }
                        match self.seed.as_mut().unwrap().poll()? {
                            SessionSeedState::Pending => return Ok(false),
                            SessionSeedState::Failed(error) => {
                                bail!("N2System random seed: {error}")
                            }
                            SessionSeedState::Cancelled => bail!("N2System random seed cancelled"),
                            SessionSeedState::Ready(material) => {
                                ensure!(
                                    material.client == self.client && material.words.len() == 1,
                                    "N2System random seed owner/extent"
                                );
                                self.rng =
                                    Some(crysirror_core::random::Mt19937::new(material.words[0]));
                                self.seed = None;
                            }
                        }
                    }
                    // Rejection sampling preserves [0,max) without modulo bias.
                    // This is an owned portable stream, not the Windows CRT RNG.
                    let bound = max as u32;
                    let threshold = bound.wrapping_neg() % bound;
                    let value = loop {
                        let n = self.rng.as_mut().unwrap().next_u32();
                        if n >= threshold {
                            break n % bound;
                        }
                    };
                    Value::Number(value as f32)
                }
            }
            Builtin::String => {
                let format = args.string(0)?;
                let strings = (1..args.len())
                    .map(|i| args.string(i))
                    .collect::<Result<Vec<_>>>()?;
                let arguments = (1..args.len())
                    .map(|i| {
                        if matches!(args.value(i).scalar(), Value::Number(_) | Value::Boolean(_)) {
                            Ok(crysirror_text::printf_values::Value::Number(f64::from(
                                args.value(i).number()?,
                            )))
                        } else {
                            Ok(crysirror_text::printf_values::Value::Text(&strings[i - 1]))
                        }
                    })
                    .collect::<Result<Vec<_>>>()?;
                let output =
                    crysirror_text::printf_values::format(&format, &arguments, 1024 * 1024)?;
                if output.invalid {
                    host.append_log(
                        self.client,
                        "N2System String: invalid format argument retained in output",
                    )?;
                }
                Value::String(output.text)
            }
            Builtin::MilliTime => {
                Value::Number(host.now_ms().saturating_sub(self.start_ms.unwrap_or(0)) as f32)
            }
            Builtin::EndScene => {
                self.machine.complete(&mut state.thread, Value::Null)?;
                state.thread.frames.clear();
                state.thread.stack.clear();
                state.thread.halted = true;
                return Ok(true);
            }
            function => bail!(
                "N2System native system service {} is not connected",
                function.name()
            ),
        };
        self.machine.complete(&mut state.thread, result)?;
        Ok(true)
    }
}

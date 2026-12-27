use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui;
use midir::{Ignore, MidiInput, MidiInputConnection, MidiOutput, MidiOutputConnection};

use crate::audio::{DeckId, FxUnitId};
use crate::config::{MidiBindingKey, MidiDeck, MidiFxUnit, MidiMessageKind, MidiTarget};

const RECONNECT_POLL_INTERVAL: Duration = Duration::from_secs(3);
const PICKUP_TOLERANCE: f32 = 0.035;
const EXTERNAL_DRIFT_TOLERANCE: f32 = 0.03;

/// Parsed 3-byte channel voice MIDI event emitted by a controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MidiEvent {
    NoteOn {
        channel: u8,
        note: u8,
        velocity: u8,
    },
    NoteOff {
        channel: u8,
        note: u8,
    },
    ControlChange {
        channel: u8,
        cc: u8,
        value: u8,
    },
}

impl MidiEvent {
    /// Returns the persistent binding key identifying this control on the controller.
    pub fn binding_key(self) -> MidiBindingKey {
        match self {
            Self::NoteOn { channel, note, .. } | Self::NoteOff { channel, note } => {
                MidiBindingKey {
                    channel,
                    kind: MidiMessageKind::Note,
                    number: note,
                }
            }
            Self::ControlChange { channel, cc, .. } => MidiBindingKey {
                channel,
                kind: MidiMessageKind::Cc,
                number: cc,
            },
        }
    }

    /// Returns `true` when this event represents an intentional press/move for MIDI Learn
    /// (ignores Note Off so releasing a physical pad does not overwrite a freshly learned slot).
    pub fn is_learnable_trigger(self) -> bool {
        matches!(self, Self::NoteOn { .. } | Self::ControlChange { .. })
    }
}

/// Parses raw 3-byte MIDI packets (`Note On`, `Note Off`, `Control Change`), returning `None`
/// for clock/SysEx/pitch-bend/malformed packets.
pub fn parse_midi_bytes(bytes: &[u8]) -> Option<MidiEvent> {
    if bytes.len() < 3 {
        return None;
    }
    let status = bytes[0];
    if (status & 0x80) == 0 || (bytes[1] & 0x80) != 0 || (bytes[2] & 0x80) != 0 {
        return None;
    }
    let msg_type = status & 0xF0;
    let channel = status & 0x0F;
    let data1 = bytes[1];
    let data2 = bytes[2];

    match msg_type {
        0x80 => Some(MidiEvent::NoteOff {
            channel,
            note: data1,
        }),
        0x90 => {
            if data2 == 0 {
                Some(MidiEvent::NoteOff {
                    channel,
                    note: data1,
                })
            } else {
                Some(MidiEvent::NoteOn {
                    channel,
                    note: data1,
                    velocity: data2,
                })
            }
        }
        0xB0 => Some(MidiEvent::ControlChange {
            channel,
            cc: data1,
            value: data2,
        }),
        _ => None,
    }
}

pub fn midi_deck_to_deck_id(deck: MidiDeck) -> DeckId {
    match deck {
        MidiDeck::A => DeckId::A,
        MidiDeck::B => DeckId::B,
    }
}

pub fn deck_id_to_midi_deck(deck: DeckId) -> MidiDeck {
    match deck {
        DeckId::A => MidiDeck::A,
        DeckId::B => MidiDeck::B,
    }
}

pub fn midi_fx_unit_to_fx_unit_id(unit: MidiFxUnit) -> FxUnitId {
    match unit {
        MidiFxUnit::Fx1 => FxUnitId::Fx1,
        MidiFxUnit::Fx2 => FxUnitId::Fx2,
    }
}

pub fn fx_unit_id_to_midi_fx_unit(unit: FxUnitId) -> MidiFxUnit {
    match unit {
        FxUnitId::Fx1 => MidiFxUnit::Fx1,
        FxUnitId::Fx2 => MidiFxUnit::Fx2,
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct TakeoverEntry {
    picked_up: bool,
    last_midi_norm: Option<f32>,
    last_applied_norm: f32,
}

/// Prevents sudden audio jumps on first physical fader/knob movement when the hardware
/// position does not match the current software value (soft-takeover / pickup mode).
#[derive(Debug, Default)]
pub struct SoftTakeover {
    entries: HashMap<MidiTarget, TakeoverEntry>,
}

impl SoftTakeover {
    pub fn new() -> Self {
        Self::default()
    }

    /// Evaluates an incoming normalized MIDI value (`0.0..=1.0`) against `current_sw_norm`
    /// (`0.0..=1.0`). Returns `Some(norm)` once the physical control picks up the software value.
    pub fn process(
        &mut self,
        target: MidiTarget,
        midi_norm: f32,
        current_sw_norm: f32,
    ) -> Option<f32> {
        if !midi_norm.is_finite() || !current_sw_norm.is_finite() {
            return None;
        }
        let midi = midi_norm.clamp(0.0, 1.0);
        let sw = current_sw_norm.clamp(0.0, 1.0);
        let entry = self.entries.entry(target).or_default();

        // If software was moved externally (mouse / tablet remote / Sync), require fresh pickup.
        // FxParam2 can also control discrete 4-step Echo beat divisions (0, 1/3, 2/3, 1), so
        // allow the quantized software value corresponding to our last applied MIDI position.
        if entry.picked_up {
            let matches_continuous =
                (sw - entry.last_applied_norm).abs() <= EXTERNAL_DRIFT_TOLERANCE;
            let matches_quantized_fx = matches!(target, MidiTarget::FxParam2(_)) && {
                let quantized = (entry.last_applied_norm * 3.0).round() / 3.0;
                (sw - quantized).abs() <= EXTERNAL_DRIFT_TOLERANCE
            };
            if !matches_continuous && !matches_quantized_fx {
                entry.picked_up = false;
            }
        }

        if !entry.picked_up {
            let within_band = (midi - sw).abs() <= PICKUP_TOLERANCE;
            let crossed = entry
                .last_midi_norm
                .is_some_and(|prev| (prev - sw) * (midi - sw) <= 0.0);
            if within_band || crossed {
                entry.picked_up = true;
            }
        }

        entry.last_midi_norm = Some(midi);
        if entry.picked_up {
            entry.last_applied_norm = midi;
            Some(midi)
        } else {
            None
        }
    }

    pub fn reset_all(&mut self) {
        self.entries.clear();
    }

    pub fn reset_target(&mut self, target: MidiTarget) {
        self.entries.remove(&target);
    }
}

/// Per-deck toggle & pad states reflected back to mapped controller LEDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DeckLedState {
    pub playing: bool,
    pub loop_enabled: bool,
    pub custom_loop_in: bool,
    pub custom_loop_active: bool,
    pub synced: bool,
    pub key_lock: bool,
    pub pfl: bool,
    pub echo_out: bool,
    pub kill_high: bool,
    pub kill_mid: bool,
    pub kill_low: bool,
    pub hot_cues: [bool; 4],
}

/// Per-FX-unit toggle & routing states reflected back to mapped controller LEDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FxLedState {
    pub enabled: bool,
    pub route_a: bool,
    pub route_b: bool,
    pub route_master: bool,
}

/// Complete LED feedback state across Deck A, Deck B, FX 1, and FX 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MidiLedSnapshot {
    pub deck_a: DeckLedState,
    pub deck_b: DeckLedState,
    pub fx_1: FxLedState,
    pub fx_2: FxLedState,
}

impl MidiLedSnapshot {
    fn deck(&self, deck: MidiDeck) -> &DeckLedState {
        match deck {
            MidiDeck::A => &self.deck_a,
            MidiDeck::B => &self.deck_b,
        }
    }

    fn fx(&self, unit: MidiFxUnit) -> &FxLedState {
        match unit {
            MidiFxUnit::Fx1 => &self.fx_1,
            MidiFxUnit::Fx2 => &self.fx_2,
        }
    }
}

/// Resolves whether a mapped toggle/pad control should light its controller LED, or `None` for
/// faders/momentary actions without persistent toggle state.
pub fn led_state_for_target(snapshot: &MidiLedSnapshot, target: MidiTarget) -> Option<bool> {
    match target {
        MidiTarget::DeckPlayPause(d) => Some(snapshot.deck(d).playing),
        MidiTarget::DeckLoop(d) => Some(snapshot.deck(d).loop_enabled),
        MidiTarget::DeckLoopIn(d) => Some(snapshot.deck(d).custom_loop_in),
        MidiTarget::DeckLoopOut(d) => Some(snapshot.deck(d).custom_loop_active),
        MidiTarget::DeckSync(d) => Some(snapshot.deck(d).synced),
        MidiTarget::DeckKeyLock(d) => Some(snapshot.deck(d).key_lock),
        MidiTarget::DeckPfl(d) => Some(snapshot.deck(d).pfl),
        MidiTarget::DeckEchoOut(d) => Some(snapshot.deck(d).echo_out),
        MidiTarget::DeckKillHigh(d) => Some(snapshot.deck(d).kill_high),
        MidiTarget::DeckKillMid(d) => Some(snapshot.deck(d).kill_mid),
        MidiTarget::DeckKillLow(d) => Some(snapshot.deck(d).kill_low),
        MidiTarget::DeckHotCue { deck, slot } => snapshot
            .deck(deck)
            .hot_cues
            .get(slot as usize)
            .copied(),
        MidiTarget::FxToggle(u) => Some(snapshot.fx(u).enabled),
        MidiTarget::FxRouteA(u) => Some(snapshot.fx(u).route_a),
        MidiTarget::FxRouteB(u) => Some(snapshot.fx(u).route_b),
        MidiTarget::FxRouteMaster(u) => Some(snapshot.fx(u).route_master),
        _ => None,
    }
}

/// Encodes a 3-byte LED feedback message (`127` on, `0` off) for Note or CC bindings.
pub fn encode_led_message(key: MidiBindingKey, on: bool) -> [u8; 3] {
    let ch = key.channel & 0x0F;
    let num = key.number & 0x7F;
    let val = if on { 127 } else { 0 };
    let status = match key.kind {
        MidiMessageKind::Note => 0x90 | ch,
        MidiMessageKind::Cc => 0xB0 | ch,
    };
    [status, num, val]
}

/// Read-only status snapshot consumed by the Settings UI and toolbar indicator.
#[derive(Debug, Clone, Default)]
pub struct MidiStatusSnapshot {
    pub available_devices: Vec<String>,
    pub connected_device: Option<String>,
    pub output_connected: bool,
    pub last_error: Option<String>,
}

/// Manages USB MIDI input/output connections, soft-takeover, and deduplicated LED feedback
/// cleanly off the real-time audio callback thread.
pub struct MidiManager {
    ctx: egui::Context,
    event_tx: Sender<MidiEvent>,
    event_rx: Receiver<MidiEvent>,
    desired_device: Option<String>,
    available_devices: Vec<String>,
    connected_device: Option<String>,
    in_conn: Option<MidiInputConnection<()>>,
    out_conn: Option<MidiOutputConnection>,
    last_error: Option<String>,
    last_reconnect_attempt: Option<Instant>,
    takeover: SoftTakeover,
    last_sent_leds: HashMap<MidiBindingKey, bool>,
}

impl MidiManager {
    pub fn new(ctx: egui::Context, preferred_device: Option<String>) -> Self {
        let (event_tx, event_rx) = mpsc::channel();
        let mut manager = Self {
            ctx,
            event_tx,
            event_rx,
            desired_device: None,
            available_devices: Vec::new(),
            connected_device: None,
            in_conn: None,
            out_conn: None,
            last_error: None,
            last_reconnect_attempt: None,
            takeover: SoftTakeover::new(),
            last_sent_leds: HashMap::new(),
        };
        manager.refresh_ports();
        if let Some(dev) = preferred_device {
            manager.connect_device(Some(dev));
        }
        manager
    }

    fn probe_input_ports() -> Result<Vec<String>, String> {
        let midi_in =
            MidiInput::new("WaweFX-Probe").map_err(|err| format!("MIDI enumeration error: {err}"))?;
        let mut names = Vec::new();
        for port in midi_in.ports() {
            if let Ok(name) = midi_in.port_name(&port) {
                names.push(name);
            }
        }
        Ok(names)
    }

    /// Re-enumerates available MIDI input ports from the OS backend.
    pub fn refresh_ports(&mut self) {
        match Self::probe_input_ports() {
            Ok(names) => {
                self.available_devices = names;
                if self.connected_device.is_some() || self.desired_device.is_none() {
                    self.last_error = None;
                }
            }
            Err(err) => {
                self.available_devices.clear();
                self.last_error = Some(err);
            }
        }
    }

    /// Connects to the named MIDI controller (and matching output port for LED feedback), or
    /// disconnects when `device_name` is `None`.
    pub fn connect_device(&mut self, device_name: Option<String>) {
        self.in_conn = None;
        self.out_conn = None;
        self.connected_device = None;
        self.takeover.reset_all();
        self.last_sent_leds.clear();
        while self.event_rx.try_recv().is_ok() {}

        let normalized = device_name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self.desired_device = normalized.clone();

        let Some(target_name) = normalized else {
            self.last_error = None;
            return;
        };

        self.last_reconnect_attempt = Some(Instant::now());
        self.refresh_ports();

        let mut midi_in = match MidiInput::new("WaweFX-MIDI-In") {
            Ok(m) => m,
            Err(err) => {
                self.last_error = Some(format!("Failed to initialize MIDI input: {err}"));
                return;
            }
        };
        midi_in.ignore(Ignore::SysexAndTime);

        let ports = midi_in.ports();
        let matched_in = ports
            .iter()
            .find(|p| midi_in.port_name(p).ok().as_deref() == Some(target_name.as_str()))
            .or_else(|| {
                let target_lower = target_name.to_ascii_lowercase();
                ports.iter().find(|p| {
                    midi_in
                        .port_name(p)
                        .ok()
                        .is_some_and(|n| n.to_ascii_lowercase() == target_lower)
                })
            })
            .cloned();

        let Some(in_port) = matched_in else {
            self.last_error = Some(format!("Controller '{target_name}' is not connected."));
            return;
        };

        let resolved_name = midi_in
            .port_name(&in_port)
            .unwrap_or_else(|_| target_name.clone());

        let tx = self.event_tx.clone();
        let ctx = self.ctx.clone();
        match midi_in.connect(
            &in_port,
            "wawefx-midi-input",
            move |_ts, bytes, _| {
                if let Some(ev) = parse_midi_bytes(bytes)
                    && tx.send(ev).is_ok()
                {
                    ctx.request_repaint();
                }
            },
            (),
        ) {
            Ok(conn) => {
                self.in_conn = Some(conn);
                self.connected_device = Some(resolved_name.clone());
                self.last_error = None;
                self.connect_matching_output(&resolved_name);
            }
            Err(err) => {
                self.last_error = Some(format!("Failed to open MIDI port '{resolved_name}': {err}"));
            }
        }
    }

    fn connect_matching_output(&mut self, input_name: &str) {
        let Ok(midi_out) = MidiOutput::new("WaweFX-MIDI-Out") else {
            return;
        };
        let ports = midi_out.ports();
        let port_names: Vec<String> = ports
            .iter()
            .map(|p| midi_out.port_name(p).unwrap_or_default())
            .collect();

        if let Some(idx) = match_output_port_index(input_name, &port_names)
            && let Ok(conn) = midi_out.connect(&ports[idx], "wawefx-midi-output")
        {
            self.out_conn = Some(conn);
        }
    }

    /// Periodically detects hot-unplugged controllers and reconnects to `desired_device` once
    /// it reappears in the OS MIDI port list.
    pub fn maybe_auto_reconnect(&mut self) {
        let Some(target) = self.desired_device.clone() else {
            return;
        };
        if self
            .last_reconnect_attempt
            .is_some_and(|t| t.elapsed() < RECONNECT_POLL_INTERVAL)
        {
            return;
        }
        self.last_reconnect_attempt = Some(Instant::now());

        let Ok(ports) = Self::probe_input_ports() else {
            return;
        };
        self.available_devices = ports;

        if let Some(connected) = self.connected_device.clone() {
            let connected_lower = connected.to_ascii_lowercase();
            let still_present = self
                .available_devices
                .iter()
                .any(|d| d == &connected || d.to_ascii_lowercase() == connected_lower);
            if !still_present {
                self.in_conn = None;
                self.out_conn = None;
                self.connected_device = None;
                self.takeover.reset_all();
                self.last_sent_leds.clear();
                while self.event_rx.try_recv().is_ok() {}
                self.last_error = Some(format!(
                    "Controller '{connected}' disconnected. Waiting to reconnect..."
                ));
            }
            return;
        }

        let target_lower = target.to_ascii_lowercase();
        let present = self
            .available_devices
            .iter()
            .any(|d| d == &target || d.to_ascii_lowercase() == target_lower);
        if present {
            self.connect_device(Some(target));
        }
    }

    pub fn is_waiting_for_reconnect(&self) -> bool {
        self.desired_device.is_some() && self.connected_device.is_none()
    }

    /// Drains all pending incoming MIDI events without blocking.
    pub fn poll_events(&self) -> Vec<MidiEvent> {
        let mut events = Vec::new();
        while let Ok(ev) = self.event_rx.try_recv() {
            events.push(ev);
        }
        events
    }

    pub fn takeover_process(
        &mut self,
        target: MidiTarget,
        midi_norm: f32,
        current_sw_norm: f32,
    ) -> Option<f32> {
        self.takeover.process(target, midi_norm, current_sw_norm)
    }

    pub fn reset_takeover_target(&mut self, target: MidiTarget) {
        self.takeover.reset_target(target);
    }

    /// Sends LED updates for mapped toggle/pad controls whenever their state changes.
    pub fn sync_leds(
        &mut self,
        mappings: &HashMap<MidiBindingKey, MidiTarget>,
        snapshot: &MidiLedSnapshot,
    ) {
        let Some(ref mut out) = self.out_conn else {
            return;
        };

        let mut desired: HashMap<MidiBindingKey, bool> = HashMap::new();
        for (&key, &target) in mappings {
            if let Some(on) = led_state_for_target(snapshot, target) {
                desired.insert(key, on);
            }
        }

        // Turn off LEDs for keys that were previously tracked and then unbound/cleared.
        let removed_keys: Vec<(MidiBindingKey, bool)> = self
            .last_sent_leds
            .iter()
            .filter_map(|(&k, &was_on)| (!desired.contains_key(&k)).then_some((k, was_on)))
            .collect();
        for (key, was_on) in removed_keys {
            if was_on {
                let msg = encode_led_message(key, false);
                let _ = out.send(&msg);
            }
            self.last_sent_leds.remove(&key);
        }

        for (key, on) in desired {
            if self.last_sent_leds.get(&key).copied() != Some(on) {
                let msg = encode_led_message(key, on);
                if out.send(&msg).is_ok() {
                    self.last_sent_leds.insert(key, on);
                }
            }
        }
    }

    pub fn status(&self) -> MidiStatusSnapshot {
        MidiStatusSnapshot {
            available_devices: self.available_devices.clone(),
            connected_device: self.connected_device.clone(),
            output_connected: self.out_conn.is_some(),
            last_error: self.last_error.clone(),
        }
    }
}

/// Finds the best matching MIDI output port index for a given MIDI input port name,
/// handling exact matches, Windows `MIDIIN2 (Device)` -> `MIDIOUT2 (Device)` pairs,
/// `In` -> `Out` suffixes, and device-name prefixes without matching generic ports.
fn match_output_port_index(input_name: &str, output_names: &[String]) -> Option<usize> {
    let input_trimmed = input_name.trim();
    if input_trimmed.is_empty() {
        return None;
    }
    let input_lower = input_trimmed.to_ascii_lowercase();

    // 1. Exact match
    if let Some(idx) = output_names.iter().position(|n| n == input_trimmed) {
        return Some(idx);
    }
    // 2. Case-insensitive exact match
    if let Some(idx) = output_names
        .iter()
        .position(|n| n.to_ascii_lowercase() == input_lower)
    {
        return Some(idx);
    }
    // 3. Windows MIDIIN -> MIDIOUT pair (e.g. "MIDIIN2 (DDJ-FLX4)" -> "MIDIOUT2 (DDJ-FLX4)")
    if input_lower.contains("midiin") {
        let swapped = input_lower.replace("midiin", "midiout");
        if let Some(idx) = output_names
            .iter()
            .position(|n| n.to_ascii_lowercase() == swapped)
        {
            return Some(idx);
        }
        // Fallback: match the device name inside parentheses if output has no MIDIOUT prefix
        if let Some(start) = input_lower.find('(')
            && let Some(end) = input_lower[start + 1..].rfind(')')
        {
            let inner = input_lower[start + 1..start + 1 + end].trim();
            if !inner.is_empty()
                && let Some(idx) = output_names
                    .iter()
                    .position(|n| n.to_ascii_lowercase().contains(inner))
            {
                return Some(idx);
            }
        }
    }
    // 4. Word-level "in" -> "out" swap (e.g. "Launchpad MIDI In" -> "Launchpad MIDI Out")
    let tokens: Vec<&str> = input_lower.split_whitespace().collect();
    if tokens.iter().any(|&t| t == "in") {
        let swapped = tokens
            .iter()
            .map(|&t| if t == "in" { "out" } else { t })
            .collect::<Vec<_>>()
            .join(" ");
        if let Some(idx) = output_names
            .iter()
            .position(|n| n.to_ascii_lowercase() == swapped)
        {
            return Some(idx);
        }
    }
    // 5. Device prefix before '(' / '[', excluding generic prefixes like "midi" / "usb"
    let prefix = input_lower
        .split(['(', '['])
        .next()
        .unwrap_or(&input_lower)
        .trim();
    let is_generic = matches!(prefix, "" | "midi" | "midiin" | "usb" | "usb midi" | "input");
    if !is_generic
        && let Some(idx) = output_names
            .iter()
            .position(|n| n.to_ascii_lowercase().contains(prefix))
    {
        return Some(idx);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_note_on_note_off_and_cc_packets() {
        assert_eq!(
            parse_midi_bytes(&[0x92, 60, 127]),
            Some(MidiEvent::NoteOn {
                channel: 2,
                note: 60,
                velocity: 127
            })
        );
        // Note On with velocity 0 is semantically Note Off in MIDI.
        assert_eq!(
            parse_midi_bytes(&[0x90, 48, 0]),
            Some(MidiEvent::NoteOff {
                channel: 0,
                note: 48
            })
        );
        assert_eq!(
            parse_midi_bytes(&[0x81, 48, 64]),
            Some(MidiEvent::NoteOff {
                channel: 1,
                note: 48
            })
        );
        assert_eq!(
            parse_midi_bytes(&[0xB6, 31, 96]),
            Some(MidiEvent::ControlChange {
                channel: 6,
                cc: 31,
                value: 96
            })
        );
        assert_eq!(parse_midi_bytes(&[0xF8]), None);
        assert_eq!(parse_midi_bytes(&[0x90, 60]), None);
    }

    #[test]
    fn soft_takeover_prevents_jump_and_picks_up_on_cross_and_external_change() {
        let mut takeover = SoftTakeover::new();
        let target = MidiTarget::Crossfader;

        // Software is at center (0.50); physical slider starts far left (0.10) -> no jump.
        assert_eq!(takeover.process(target, 0.10, 0.50), None);
        assert_eq!(takeover.process(target, 0.30, 0.50), None);

        // Moving across 0.50 picks up seamlessly and tracks live afterward.
        assert_eq!(takeover.process(target, 0.56, 0.50), Some(0.56));
        assert_eq!(takeover.process(target, 0.72, 0.56), Some(0.72));

        // If mouse moves software back to 0.10 while hardware sits near 0.72, disarm takeover.
        assert_eq!(takeover.process(target, 0.74, 0.10), None);
        assert_eq!(takeover.process(target, 0.11, 0.10), Some(0.11));
    }

    #[test]
    fn led_feedback_mapping_and_encoding_match_midi_spec() {
        let mut snap = MidiLedSnapshot::default();
        snap.deck_a.playing = true;
        snap.deck_a.custom_loop_in = true;
        snap.deck_a.custom_loop_active = true;
        snap.deck_a.hot_cues[2] = true;
        snap.deck_b.echo_out = true;
        snap.fx_1.enabled = true;
        snap.fx_1.route_master = true;
        snap.fx_2.route_b = true;

        assert_eq!(
            led_state_for_target(&snap, MidiTarget::DeckPlayPause(MidiDeck::A)),
            Some(true)
        );
        assert_eq!(
            led_state_for_target(&snap, MidiTarget::DeckLoopIn(MidiDeck::A)),
            Some(true)
        );
        assert_eq!(
            led_state_for_target(&snap, MidiTarget::DeckLoopOut(MidiDeck::A)),
            Some(true)
        );
        assert_eq!(
            led_state_for_target(&snap, MidiTarget::DeckHotCue { deck: MidiDeck::A, slot: 2 }),
            Some(true)
        );
        assert_eq!(
            led_state_for_target(&snap, MidiTarget::DeckEchoOut(MidiDeck::B)),
            Some(true)
        );
        assert_eq!(
            led_state_for_target(&snap, MidiTarget::FxToggle(MidiFxUnit::Fx1)),
            Some(true)
        );
        assert_eq!(
            led_state_for_target(&snap, MidiTarget::FxRouteMaster(MidiFxUnit::Fx1)),
            Some(true)
        );
        assert_eq!(
            led_state_for_target(&snap, MidiTarget::FxRouteB(MidiFxUnit::Fx2)),
            Some(true)
        );
        assert_eq!(
            led_state_for_target(&snap, MidiTarget::FxWet(MidiFxUnit::Fx1)),
            None
        );
        assert_eq!(
            led_state_for_target(&snap, MidiTarget::Crossfader),
            None
        );

        let note_key = MidiBindingKey {
            channel: 3,
            kind: MidiMessageKind::Note,
            number: 42,
        };
        assert_eq!(encode_led_message(note_key, true), [0x93, 42, 127]);
        assert_eq!(encode_led_message(note_key, false), [0x93, 42, 0]);

        let cc_key = MidiBindingKey {
            channel: 1,
            kind: MidiMessageKind::Cc,
            number: 16,
        };
        assert_eq!(encode_led_message(cc_key, true), [0xB1, 16, 127]);
    }

    #[test]
    fn parse_midi_bytes_rejects_malformed_status_or_data_bytes() {
        assert_eq!(parse_midi_bytes(&[0x70, 60, 127]), None);
        assert_eq!(parse_midi_bytes(&[0x90, 0x90, 60]), None);
        assert_eq!(parse_midi_bytes(&[0xB0, 10, 0x80]), None);
        assert_eq!(parse_midi_bytes(&[0x80, 0xFF, 0]), None);
    }

    #[test]
    fn soft_takeover_tracks_quantized_fx_echo_beats_and_ignores_non_finite() {
        let mut takeover = SoftTakeover::new();
        let target = MidiTarget::FxParam2(MidiFxUnit::Fx1);

        // Simulate 4-step quantized Echo beat divisions (0.0, 1/3, 2/3, 1.0).
        let mut sw_step: usize = 0;
        let sweep = [0.0_f32, 0.05, 0.10, 0.14, 0.20, 0.35, 0.55, 0.72, 0.90, 1.0];
        for &midi in &sweep {
            let sw_norm = sw_step as f32 / 3.0;
            let out = takeover
                .process(target, midi, sw_norm)
                .expect("quantized FX Echo knob must stay picked up across sweep");
            assert_eq!(out, midi);
            sw_step = ((out * 3.0).round() as usize).min(3);
        }
        assert_eq!(sw_step, 3);

        // External mouse jump back to step 0 must still disarm soft takeover.
        assert_eq!(takeover.process(target, 0.95, 0.0), None);
        assert_eq!(takeover.process(target, 0.02, 0.0), Some(0.02));

        // Non-finite inputs must never poison takeover state.
        assert_eq!(takeover.process(target, f32::NAN, 0.0), None);
        assert_eq!(takeover.process(target, 0.02, f32::INFINITY), None);
    }

    #[test]
    fn matches_windows_and_cross_platform_midi_output_ports() {
        let win_outputs = vec![
            "Microsoft GS Wavetable Synth".to_string(),
            "MIDIOUT2 (DDJ-FLX4)".to_string(),
            "Launchpad Mini MK3 MIDI Out".to_string(),
        ];
        assert_eq!(
            match_output_port_index("MIDIIN2 (DDJ-FLX4)", &win_outputs),
            Some(1)
        );
        assert_eq!(
            match_output_port_index("Launchpad Mini MK3 MIDI In", &win_outputs),
            Some(2)
        );
        // Generic "MIDI (...)" prefix must not falsely bind to an unrelated port.
        let generic_outputs = vec![
            "Microsoft GS Wavetable Synth".to_string(),
            "LoopMIDI Virtual Port".to_string(),
        ];
        assert_eq!(
            match_output_port_index("MIDI (Unrelated Device)", &generic_outputs),
            None
        );
    }
}

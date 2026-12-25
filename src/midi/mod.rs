use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui;
use midir::{Ignore, MidiInput, MidiInputConnection, MidiOutput, MidiOutputConnection};

use crate::audio::{DeckId, FxUnitId};
use crate::config::{MidiBindingKey, MidiDeck, MidiFxUnit, MidiMessageKind, MidiTarget};

const RECONNECT_POLL_INTERVAL: Duration = Duration::from_secs(3);
const PICKUP_TOLERANCE: f32 = 0.035;
const EXTERNAL_DRIFT_TOLERANCE: f32 = 0.025;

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
    let msg_type = status & 0xF0;
    let channel = status & 0x0F;
    let data1 = bytes[1] & 0x7F;
    let data2 = bytes[2] & 0x7F;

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
        let midi = midi_norm.clamp(0.0, 1.0);
        let sw = current_sw_norm.clamp(0.0, 1.0);
        let entry = self.entries.entry(target).or_default();

        // If software was moved externally (mouse / tablet remote / Sync), require fresh pickup.
        if entry.picked_up && (sw - entry.last_applied_norm).abs() > EXTERNAL_DRIFT_TOLERANCE {
            entry.picked_up = false;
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
    last_reconnect_attempt: Instant,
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
            last_reconnect_attempt: Instant::now() - RECONNECT_POLL_INTERVAL,
            takeover: SoftTakeover::new(),
            last_sent_leds: HashMap::new(),
        };
        manager.refresh_ports();
        if let Some(dev) = preferred_device {
            manager.connect_device(Some(dev));
        }
        manager
    }

    /// Re-enumerates available MIDI input ports from the OS backend.
    pub fn refresh_ports(&mut self) {
        match MidiInput::new("WaweFX-Probe") {
            Ok(midi_in) => {
                let mut names = Vec::new();
                for port in midi_in.ports() {
                    if let Ok(name) = midi_in.port_name(&port) {
                        names.push(name);
                    }
                }
                self.available_devices = names;
                self.last_error = None;
            }
            Err(err) => {
                self.available_devices.clear();
                self.last_error = Some(format!("MIDI enumeration error: {err}"));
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

        let normalized = device_name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self.desired_device = normalized.clone();

        let Some(target_name) = normalized else {
            self.last_error = None;
            return;
        };

        self.last_reconnect_attempt = Instant::now();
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
        let input_lower = input_name.to_ascii_lowercase();

        let matched = ports
            .iter()
            .find(|p| midi_out.port_name(p).ok().as_deref() == Some(input_name))
            .or_else(|| {
                ports.iter().find(|p| {
                    midi_out
                        .port_name(p)
                        .ok()
                        .is_some_and(|n| n.to_ascii_lowercase() == input_lower)
                })
            })
            .or_else(|| {
                // Controllers sometimes append distinct IN/OUT or MIDIIN2/MIDIOUT2 port suffixes.
                let prefix = input_lower
                    .split(['(', '['])
                    .next()
                    .unwrap_or(&input_lower)
                    .trim();
                (!prefix.is_empty()).then(|| {
                    ports.iter().find(|p| {
                        midi_out
                            .port_name(p)
                            .ok()
                            .is_some_and(|n| n.to_ascii_lowercase().contains(prefix))
                    })
                })?
            })
            .cloned();

        if let Some(port) = matched
            && let Ok(conn) = midi_out.connect(&port, "wawefx-midi-output")
        {
            self.out_conn = Some(conn);
        }
    }

    /// Periodically attempts to reconnect to `desired_device` if the user plugged it in after launch.
    pub fn maybe_auto_reconnect(&mut self) {
        let Some(target) = self.desired_device.clone() else {
            return;
        };
        if self.connected_device.is_some()
            || self.last_reconnect_attempt.elapsed() < RECONNECT_POLL_INTERVAL
        {
            return;
        }
        self.last_reconnect_attempt = Instant::now();
        self.refresh_ports();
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

        // Turn off LEDs for keys that were previously lit and then unbound/cleared.
        let removed_keys: Vec<MidiBindingKey> = self
            .last_sent_leds
            .iter()
            .filter_map(|(k, was_on)| (*was_on && !desired.contains_key(k)).then_some(*k))
            .collect();
        for key in removed_keys {
            let msg = encode_led_message(key, false);
            let _ = out.send(&msg);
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
}

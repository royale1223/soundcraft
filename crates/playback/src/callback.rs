use super::{
    Arc, AtomicBool, BLOCK, BTreeMap, Cmd, HashMap, HashSet, MAX_CHANNELS, MAX_CONTROL_COMMANDS_PER_CALLBACK, MeterSnapshot, MixEngine, MpscReceiver,
    OLD_SESSIONS, Ordering, OutputTrouble, Plugin, PluginEditor, PluginStateReader, PluginStates, PoisonError, PreparedInstance, Range, Receiver,
    RetiredSession, ReturnReceiver, ReturnSender, Samples, Sender, Session, Shared, SyncSender, TrackId, itu_stereo_fold, main_channels, midi,
    record, return_channel,
};
use soundcraft_mix::{LiveMidi, midi_port_bit, midi_thru};
use soundcraft_model::TrackKind;

/// How the audio output is doing, for the UI.
#[derive(Default)]
pub(crate) struct Fault {
    /// A block panicked: output stays silent from then on.
    pub(crate) failed: AtomicBool,
    /// The device went away or the stream was invalidated: only a reconnect can restore audio.
    pub(crate) gone: AtomicBool,
    /// Blocks so far, to tell a device that stopped asking for audio.
    pub(crate) beats: std::sync::atomic::AtomicU64,
    /// The UI has been told.
    pub(crate) reported: AtomicBool,
}

impl Fault {
    /// What stopped the output, once.
    pub(crate) fn trouble(&self, stalled: bool) -> Option<OutputTrouble> {
        let trouble = if self.failed.load(Ordering::Relaxed) {
            OutputTrouble::Bug
        } else if self.gone.load(Ordering::Relaxed) {
            OutputTrouble::Gone
        } else if stalled {
            OutputTrouble::Stalled
        } else {
            return None;
        };
        (!self.reported.swap(true, Ordering::Relaxed)).then_some(trouble)
    }
}

/// How long a playing output may go without a block before it counts as stalled.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) const STALL: std::time::Duration = std::time::Duration::from_secs(2);

/// True once the block count `beats` has stood still for `STALL` while playing; `seen` is the
/// count last seen and since when.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn stalled(seen: &mut Option<(u64, std::time::Instant)>, beats: u64, playing: bool) -> bool {
    match *seen {
        Some((b, since)) if playing && b == beats => since.elapsed() >= STALL,
        _ => {
            *seen = Some((beats, std::time::Instant::now()));
            false
        }
    }
}

/// Fill one block with `fill`. If it panics, the block and every later one are silent and the
/// transport stops, rather than the panic taking the app down.
pub(crate) fn guarded_block(fault: &Fault, shared: &Shared, out: &mut [f32], fill: impl FnOnce(&mut [f32])) {
    fault.beats.fetch_add(1, Ordering::Relaxed);
    if fault.failed.load(Ordering::Relaxed) || std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fill(out))).is_err() {
        fault.failed.store(true, Ordering::Relaxed);
        shared.playing.store(false, Ordering::Relaxed);
        out.fill(0.0);
    }
}

/// Length of the output fade when playback starts or stops, so the waveform is not cut mid-cycle.
const FADE_SECONDS: f64 = 0.01;

/// State owned by the audio callback.
pub(crate) struct AudioState {
    pub(crate) rx: Receiver<Cmd>,
    /// A second session command is held until the next callback so only one structural sync runs
    /// during any single device block.
    pub(crate) deferred: Option<Cmd>,
    /// Replaced state that cannot fit in the return ring stays owned here. Further commands
    /// wait for retirement capacity so another update can never overwrite and destroy it.
    pub(crate) pending_old_session: Option<RetiredSession>,
    /// A retired plugin batch that could not fit in the bounded return queue stays owned here.
    pub(crate) pending_garbage: Option<Vec<Box<dyn Plugin>>>,
    pub(crate) shared: Arc<Shared>,
    pub(crate) session: Arc<Session>,
    pub(crate) mix: Box<MixEngine>,
    pub(crate) pos: Samples,
    pub(crate) playing: bool,
    end: Option<Samples>,
    looped: Option<Range>,
    /// Rendered frames waiting to be consumed (planar, main channels) and the fractional read index.
    pub(crate) pending: Vec<Vec<f32>>,
    /// Active channel count within the fixed-capacity `pending` workspace.
    pub(crate) pending_channels: usize,
    /// Stereo fold-down gains per main channel (used when the device has fewer channels).
    fold: [(f32, f32); MAX_CHANNELS],
    pub(crate) pending_len: usize,
    read: f64,
    pub(crate) speaker_guard: SpeakerGuard,
    /// Gain applied to the device output for start/stop fades (0..=1); 1 in steady state.
    pub(crate) out_gain: f32,
    /// A stop fading out: the position playback stopped at, restored once the fade ends.
    pub(crate) stopping: Option<Samples>,
    /// Stream shutdown also silences live input after the stop fade completes.
    output_shutdown: bool,
    /// A locate during playback fading out at the old position: the position to jump to once
    /// silent, after which the output fades back in. Jumping mid-waveform clicked.
    pub(crate) locating: Option<Samples>,
    /// Start/stop fades are on; tests comparing exact PCM from the first sample turn them off.
    pub(crate) fades: bool,
    pub(crate) feedback_guard: FeedbackGuard,
    pub(crate) device_rate: f64,
    pub(crate) input: Option<Arc<record::InputRing>>,
    pub(crate) recording: bool,
    midi: Option<Arc<midi::MidiFeed>>,
    /// Live MIDI events of this callback not played yet: frames (session rate) until each is due.
    midi_pending: Vec<(i64, LiveMidi)>,
    /// The delay every live event gets so that all keep their spacing: one callback (frames).
    midi_delay: i64,
    /// Ports ([`midi_port_bit`]) that lost events and still have to let go of their notes in
    /// the engine: it is told with the next block it renders.
    midi_lost: u64,
    /// For each port (by the place of its bit in `midi_lost`), the time up to which its losses
    /// were dealt with at their mark in the queue: the port's flag for the same loss, seen a
    /// callback later, is not a second loss.
    midi_loss_seen: [i64; 64],
    /// For each port, the time of the last loss that was dealt with from the port's flag (and
    /// written to the take from it): the mark of that same loss, which gets into the queue only
    /// with the next event, is not a second loss.
    midi_flag_seen: [i64; 64],
    /// The transport speed of the last callback: the playhead moved at it while the events the
    /// next callback takes were arriving.
    midi_speed: f64,
    /// Times loop recording went back to the start of the loop since the take was last written
    /// to. A short loop goes round several times in one callback.
    midi_wraps: u8,
    /// The record pass a command of this callback ended, to be confirmed once the MIDI that
    /// arrived up to that command is written down.
    midi_ended: Option<u64>,
    /// The transport stopped while a record pass ran. The pass goes on until the command that
    /// ends it (the UI sends the two one after the other, and they may reach two callbacks):
    /// what arrived before the stop is still written down. The value is the time up to which
    /// that holds, which is when the transport stopped (after playback ran to its end by itself
    /// the UI ends the pass only when it notices; for a Stop it gives the time itself, a little
    /// earlier). The ages of the pass's last events are counted up to then.
    midi_stopped: Option<i64>,
    /// A command of this callback started a pass that the UI had begun while the transport was
    /// running: should the pass also end in this callback, its last read of the queue still
    /// counts from when it began.
    midi_started: bool,
    /// Called between taking the MIDI in and reading the commands, for tests of what arrives
    /// right there.
    #[cfg(test)]
    pub(crate) before_commands: Option<Box<dyn FnMut() + Send>>,
    /// Called after the callback has looked at the state of the pass and before it takes the
    /// MIDI in, for tests of what happens right there.
    #[cfg(test)]
    pub(crate) before_capture: Option<Box<dyn FnMut() + Send>>,
    /// Retired plugin instances go back to the UI thread to be dropped there.
    pub(crate) garbage: SyncSender<Vec<Box<dyn Plugin>>>,
    pub(crate) old_sessions: Option<ReturnSender<RetiredSession>>,
    /// Meters of blocks rendered while the UI held the shared snapshot (`try_lock` failed), so
    /// their peaks reach it with the next block instead of being lost. Shaped on the control
    /// thread and replaced with each session ([`Cmd::Session`]) so the callback never inserts
    /// entries.
    pub(crate) unsent: Box<MeterSnapshot>,
}

/// Callback-owned conservative detector for a loud, persistent near-sine input.
/// It ducks only the live monitor send; capture samples remain untouched.
#[derive(Default)]
pub(crate) struct FeedbackGuard {
    pub(crate) hot_blocks: u16,
    pub(crate) gain: f32,
    pub(crate) previous_rms: f32,
}

impl FeedbackGuard {
    pub(crate) fn update(&mut self, input: &[Vec<f32>], frames: usize, sample_rate: u32, active: bool) -> f32 {
        if active && frames >= 32 {
            let rms = input
                .iter()
                .filter_map(|channel| channel.get(..frames))
                .map(|samples| {
                    let energy = samples.iter().map(|sample| f64::from(*sample) * f64::from(*sample)).sum::<f64>();
                    (energy / frames as f64).sqrt() as f32
                })
                .fold(0.0f32, f32::max);
            let narrowband = input.iter().any(|channel| resonant_input(channel, frames, sample_rate));
            let rising_or_excessive = rms > 0.2 && (rms > self.previous_rms * 1.04 || rms > 0.8);
            self.previous_rms = rms;
            if narrowband && rising_or_excessive {
                self.hot_blocks = self.hot_blocks.saturating_add(1);
                if self.hot_blocks >= 8 {
                    self.gain = (self.gain * 0.72).max(0.125);
                }
            } else {
                self.hot_blocks = 0;
                self.gain = (self.gain + 0.02).min(1.0);
            }
        } else {
            self.hot_blocks = 0;
            self.previous_rms = 0.0;
            self.gain = (self.gain + 0.02).min(1.0);
        }
        self.gain
    }
}

/// Per-sample device-output ceiling with an immediate attack and a 50 ms release.
#[derive(Clone, Copy)]
pub(crate) struct SpeakerGuard {
    pub(crate) gain: f32,
}

impl SpeakerGuard {
    pub(crate) const CEILING: f32 = 0.891_250_9; // −1 dBFS

    pub(crate) fn process(&mut self, frame: &mut [f32], sample_rate: f64, enabled: bool) {
        if enabled {
            let peak = frame.iter().fold(0.0f32, |p, sample| p.max(sample.abs()));
            if peak > Self::CEILING {
                self.gain = (Self::CEILING / peak).min(self.gain);
            } else {
                let release = (1.0 / (sample_rate * 0.05).max(1.0)) as f32;
                self.gain = (self.gain + (1.0 - self.gain) * release).min(1.0);
            }
            for sample in frame {
                *sample = (*sample * self.gain).clamp(-Self::CEILING, Self::CEILING);
            }
        } else {
            for sample in frame {
                *sample = sample.clamp(-1.0, 1.0);
            }
        }
    }
}

/// Detect whether one narrow frequency bin dominates a loud monitor input. The bounded
/// Goertzel scan uses no scratch allocation and only checks roughly 200 Hz–4 kHz.
pub(crate) fn resonant_input(samples: &[f32], frames: usize, sample_rate: u32) -> bool {
    let Some(samples) = samples.get(..frames) else {
        return false;
    };
    let sum_sq = samples.iter().map(|sample| f64::from(*sample) * f64::from(*sample)).sum::<f64>();
    let rms = (sum_sq / frames as f64).sqrt();
    if rms < 0.2 {
        return false;
    }
    let mut dominant = 0.0f64;
    let rate = f64::from(sample_rate.max(1));
    let first_bin = ((200.0 * frames as f64 / rate).ceil() as usize).max(1);
    let last_bin = ((4_000.0 * frames as f64 / rate).floor() as usize).min(frames / 2);
    if first_bin > last_bin {
        return false;
    }
    for bin in first_bin..=last_bin {
        let omega = std::f64::consts::TAU * bin as f64 / frames as f64;
        let coeff = 2.0 * omega.cos();
        let (mut s1, mut s2) = (0.0f64, 0.0f64);
        for &sample in samples {
            let s0 = f64::from(sample) + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        let power = (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0);
        dominant = dominant.max(power / (frames as f64 * sum_sq.max(1.0e-12)));
    }
    dominant > 0.22
}

/// Live MIDI events one device callback can take in. More than that in one callback counts as
/// lost input for the ports concerned (see `take_midi`).
pub(crate) const MIDI_EVENTS: usize = 256;

pub(crate) fn new_engine(sr: f32) -> MixEngine {
    let mut m = MixEngine::new(sr, BLOCK);
    m.midi = Vec::with_capacity(MIDI_EVENTS);
    m.set_external_instances(true);
    m.metronome = true;
    // Reserve the maximum supported input layout for this engine instance. The active channel
    // count is carried separately so input-channel changes do not resize per-block buffers.
    m.input = (0..MAX_CHANNELS).map(|_| vec![0.0; BLOCK]).collect();
    m
}

impl AudioState {
    pub(crate) fn new(
        rx: Receiver<Cmd>,
        shared: Arc<Shared>,
        session: Arc<Session>,
        device_rate: f64,
        garbage: SyncSender<Vec<Box<dyn Plugin>>>,
    ) -> Self {
        let sr = session.sample_rate.as_f64() as f32;
        let nch = main_channels(&session);
        let unsent = Box::new(MeterSnapshot::shaped(&session));
        // Construct the initial routing, strip buffers and meter storage before the device stream
        // starts invoking this state. The output workspace covers every supported main layout so
        // later format changes only alter its active channel count.
        let mut mix = Box::new(new_engine(sr));
        #[cfg(feature = "plugin-hosts")]
        mix.ensure_synced(&session);
        #[cfg(not(feature = "plugin-hosts"))]
        mix.prepare_realtime(&session, 0);
        AudioState {
            garbage,
            old_sessions: None,
            deferred: None,
            pending_old_session: None,
            pending_garbage: None,
            fold: fold_gains(&session),
            rx,
            shared,
            mix,
            session,
            pos: 0,
            playing: false,
            end: None,
            looped: None,
            pending: (0..MAX_CHANNELS).map(|_| vec![0.0; BLOCK]).collect(),
            pending_channels: nch,
            pending_len: 0,
            read: 0.0,
            speaker_guard: SpeakerGuard { gain: 1.0 },
            out_gain: 1.0,
            stopping: None,
            output_shutdown: false,
            locating: None,
            fades: true,
            feedback_guard: FeedbackGuard { hot_blocks: 0, gain: 1.0, previous_rms: 0.0 },
            device_rate,
            input: None,
            recording: false,
            midi: None,
            midi_pending: Vec::with_capacity(MIDI_EVENTS),
            midi_delay: 0,
            midi_lost: 0,
            midi_loss_seen: [i64::MIN; 64],
            midi_flag_seen: [i64::MIN; 64],
            midi_speed: 1.0,
            midi_wraps: 0,
            midi_ended: None,
            midi_stopped: None,
            midi_started: false,
            #[cfg(test)]
            before_commands: None,
            #[cfg(test)]
            before_capture: None,
            unsent,
        }
    }

    pub(crate) fn drain(&mut self) {
        if !self.flush_garbage() {
            self.shared.playing.store(self.transport_playing(), Ordering::Relaxed);
            return;
        }
        if let Some(old) = self.pending_old_session.take() {
            if let Some(tx) = &mut self.old_sessions {
                match tx.try_send(old) {
                    Ok(()) => {}
                    Err(std::sync::mpsc::TrySendError::Full(old) | std::sync::mpsc::TrySendError::Disconnected(old)) => {
                        self.pending_old_session = Some(old);
                        self.shared.playing.store(self.transport_playing(), Ordering::Relaxed);
                        return;
                    }
                }
            } else {
                self.pending_old_session = Some(old);
                self.shared.playing.store(self.transport_playing(), Ordering::Relaxed);
                return;
            }
        }
        let mut changed = false;
        let mut drained = 0;
        let mut session_updates = 0;
        loop {
            if drained >= MAX_CONTROL_COMMANDS_PER_CALLBACK {
                break;
            }
            let command = self.deferred.take().or_else(|| self.rx.try_recv().ok());
            let Some(c) = command else { break };
            if session_updates > 0 && matches!(&c, Cmd::Session(..)) {
                self.deferred = Some(c);
                break;
            }
            drained += 1;
            match c {
                Cmd::Input(r) => {
                    if let Some(old) = self.input.replace(r) {
                        self.retire_state(RetiredSession { _session: None, _mix: None, _input: Some(old), _meters: None, _midi: None });
                    }
                }
                Cmd::Midi(f) => {
                    self.mix.midi_ports = Some(Arc::clone(f.ports()));
                    // The previous feed is retired with the input ring path so its last
                    // reference is never dropped here.
                    if let Some(old) = self.midi.replace(f) {
                        self.retire_state(RetiredSession { _session: None, _mix: None, _input: None, _meters: None, _midi: Some(old) });
                    }
                    // Another feed: releases of what is held now would never come.
                    self.midi_pending.clear();
                    self.midi_lost = u64::MAX;
                    // Its times are on its own clock.
                    self.midi_loss_seen = [i64::MIN; 64];
                    self.midi_flag_seen = [i64::MIN; 64];
                }
                Cmd::Recording(r, pass) => {
                    self.recording = r;
                    self.midi_wraps = 0;
                    self.midi_stopped = None;
                    // The pass has begun here: its start is no longer waited for.
                    if r && let Some(feed) = &self.midi {
                        self.midi_started = self.playing && feed.begin_pending();
                        feed.pass_begun();
                    }
                    // The UI thread waits for this pass before it builds the clips. It is told
                    // once the callback has also taken what arrived since it last looked at the
                    // MIDI queue (see `fill`).
                    if !r && pass != 0 {
                        self.midi_ended = Some(self.midi_ended.map_or(pass, |p| p.max(pass)));
                    }
                }
                Cmd::MidiMonitor(track) => {
                    if self.playing {
                        self.mix.set_live_midi_track(None);
                    } else {
                        self.mix.set_live_midi_track(track);
                        if track.is_some() {
                            self.output_shutdown = false;
                            self.stopping = None;
                            self.out_gain = 1.0;
                            self.pending_len = 0;
                            self.read = 0.0;
                        }
                    }
                }
                Cmd::MidiBatch { track, messages, len } => {
                    let len = len.min(messages.len());
                    let _ = self.mix.live_midi(track, &messages[..len]);
                }
                Cmd::Session(s, instances, mut meters) => {
                    session_updates += 1;
                    changed = true;
                    #[cfg(feature = "plugin-hosts")]
                    let retired_mix = {
                        if (s.sample_rate.as_f64() - self.session.sample_rate.as_f64()).abs() > 0.5 {
                            let mut old = std::mem::replace(&mut self.mix, Box::new(new_engine(s.sample_rate.as_f64() as f32)));
                            self.queue_garbage(old.drain_plugins());
                            self.mix.midi_ports = self.midi.as_ref().map(|f| Arc::clone(f.ports()));
                        }
                        self.mix.adopt(instances);
                        None
                    };
                    #[cfg(not(feature = "plugin-hosts"))]
                    let retired_mix = {
                        let mut prepared = instances;
                        prepared.inherit_runtime(&mut self.mix);
                        Some(std::mem::replace(&mut self.mix, prepared))
                    };
                    // The main format changed (a document edit, not steady state): resize.
                    let nch = main_channels(&s);
                    if self.pending_channels != nch {
                        self.pending_channels = nch;
                        self.pending_len = 0;
                        self.read = 0.0;
                    }
                    self.fold = fold_gains(&s);
                    meters.carry_levels(&self.unsent);
                    let old_meters = std::mem::replace(&mut self.unsent, meters);
                    let old = RetiredSession {
                        _session: Some(std::mem::replace(&mut self.session, s)),
                        _mix: retired_mix,
                        _input: None,
                        _meters: Some(old_meters),
                        _midi: None,
                    };
                    self.retire_state(old);
                }
                Cmd::OldSessions(tx) => self.old_sessions = Some(tx),
                Cmd::Play { from, end, looped } => {
                    self.mix.set_live_midi_track(None);
                    self.output_shutdown = false;
                    // Start from silence and fade in, unless a monitored input is already sounding
                    // (fading the whole output would dip it).
                    self.out_gain = if self.monitoring() || !self.fades { 1.0 } else { 0.0 };
                    self.stopping = None;
                    self.locating = None;
                    self.pos = from;
                    self.end = end;
                    self.looped = looped.filter(|r| super::loops(*r));
                    self.midi_wraps = 0;
                    self.midi_stopped = None;
                    self.playing = true;
                    self.pending_len = 0;
                    self.read = 0.0;
                    self.mix.reset();
                }
                Cmd::Stop => {
                    // A record pass runs on until the command that ends it; what arrived up to
                    // the Stop still belongs to it.
                    self.midi_stopped = (self.playing && self.recording).then(|| self.midi.as_ref().map_or(i64::MAX, |f| f.clock()));
                    if self.playing && self.fades && !self.monitoring() {
                        // Fade out over the next frames; `fill` finishes the stop.
                        if self.stopping.is_none() {
                            // A pending locate's target is where the transport already reads.
                            self.stopping = Some(self.locating.take().unwrap_or(self.pos));
                        }
                    } else {
                        self.finish_stop();
                    }
                }
                Cmd::StopOutput => {
                    let sounding = self.playing || self.monitoring();
                    self.mix.set_live_midi_track(None);
                    self.output_shutdown = true;
                    // Keep rendering through the fade even near a scheduled recording end.
                    self.end = None;
                    self.looped = None;
                    if sounding && self.fades {
                        if self.stopping.is_none() {
                            self.stopping = Some(self.locating.take().unwrap_or(self.pos));
                        }
                    } else {
                        self.finish_stop();
                    }
                }
                Cmd::Locate(at) => {
                    self.midi_stopped = None;
                    if let Some(stop_at) = &mut self.stopping {
                        *stop_at = at;
                    }
                    if self.playing && self.stopping.is_none() && self.fades && !self.monitoring() {
                        // Fade out here first; `fill` jumps once silent and fades back in.
                        self.locating = Some(at);
                    } else {
                        self.locating = None;
                        self.jump_to(at);
                    }
                }
            }
            if self.pending_old_session.is_some() {
                break;
            }
        }
        #[cfg(not(feature = "plugin-hosts"))]
        let _ = changed;
        #[cfg(feature = "plugin-hosts")]
        if changed {
            // Place adopted instances now (not only once playback starts), so editors see them;
            // `sync` creates no third-party plugins here.
            self.mix.ensure_synced(&self.session);
        }
        self.send_garbage();
        self.shared.playing.store(self.transport_playing(), Ordering::Relaxed);
    }

    pub(crate) fn retire_state(&mut self, old: RetiredSession) {
        if let Some(tx) = &mut self.old_sessions {
            match tx.try_send(old) {
                Ok(()) => {}
                Err(std::sync::mpsc::TrySendError::Full(old) | std::sync::mpsc::TrySendError::Disconnected(old)) => {
                    self.pending_old_session = Some(old);
                }
            }
        } else {
            self.pending_old_session = Some(old);
        }
    }

    fn send_garbage(&mut self) {
        if self.pending_garbage.is_some() {
            let _ = self.flush_garbage();
            return;
        }
        let g = self.mix.take_retired();
        if !g.is_empty() {
            self.queue_garbage(g);
        }
    }

    pub(crate) fn queue_garbage(&mut self, garbage: Vec<Box<dyn Plugin>>) {
        if garbage.is_empty() {
            return;
        }
        match self.garbage.try_send(garbage) {
            Ok(()) => {}
            Err(std::sync::mpsc::TrySendError::Full(garbage) | std::sync::mpsc::TrySendError::Disconnected(garbage)) => {
                self.pending_garbage = Some(garbage);
            }
        }
    }

    pub(crate) fn flush_garbage(&mut self) -> bool {
        let Some(garbage) = self.pending_garbage.take() else { return true };
        match self.garbage.try_send(garbage) {
            Ok(()) => true,
            Err(std::sync::mpsc::TrySendError::Full(garbage) | std::sync::mpsc::TrySendError::Disconnected(garbage)) => {
                self.pending_garbage = Some(garbage);
                false
            }
        }
    }

    /// Events of the ports in `lost` ([`midi_port_bit`]) will not be played, and any of them may
    /// have been a note-off or a pedal release. What is still queued from those ports goes too,
    /// so that no note-on from before the loss is played after the release, and the engine lets
    /// go of what the ports hold at its next block.
    fn midi_lost(&mut self, lost: u64) {
        if lost == 0 {
            return;
        }
        self.midi_pending.retain(|(_, e)| lost & midi_port_bit(e.port) == 0);
        self.midi_lost |= lost;
    }

    /// The transport speed now, as a factor.
    fn speed(&self) -> f64 {
        (f64::from(self.shared.speed.load(Ordering::Relaxed)) / 1000.0).clamp(0.1, 4.0)
    }

    /// Session frames to a device frame at the transport speed `speed`.
    fn step(&self, speed: f64) -> f64 {
        self.session.sample_rate.as_f64() / self.device_rate.max(1.0) * speed
    }

    /// Take the MIDI events that arrived since the callback last looked. `fill` does that before
    /// this callback's commands are read, with the state of the pass as it was then (`pass`), so
    /// that what was played up to a Stop still belongs to the pass; and once more after a command
    /// that ended a pass, for what arrived in between. `callback` is the length of the callback
    /// in session frames, `speed` the transport speed the events' ages are counted at.
    ///
    /// Of a pass that was ended, only what arrived up to the Stop is written down
    /// ([`midi::MidiFeed::record_until`], asked for every entry); the rest is played like any
    /// live input. Of a pass the UI has begun during playback whose command has not been read
    /// yet, what arrived since it began is written down already
    /// ([`midi::MidiFeed::record_from`]).
    ///
    /// Recording and playing are separate from here on. While a pass runs, each event is written
    /// to the take now, at the position it arrived at (the position of this callback less the
    /// event's age). To be heard, each is due `callback` session frames after it arrived, so that
    /// events keep their spacing instead of bunching up at the start of a block; that countdown
    /// is only for playing and never moves the recorded position.
    ///
    /// An age is real time; the playhead covered it at the transport speed of the callback
    /// before this one (half speed: half as many session frames). That speed is kept from then:
    /// by now the UI may have set another (it puts the speed back before a Stop). A callback
    /// reads the speed once, and renders at the very speed it keeps for the next one.
    ///
    /// To be played, events stay in the order they arrived in: one is never due before an
    /// earlier one that is still waiting (a callback shorter than the one before would
    /// otherwise put a release ahead of its note-on).
    ///
    /// Lost input has its place in that order. The events of a lost port that arrived before
    /// the loss are written to the take but not played (their releases may be missing); the mark
    /// follows them in the take; what arrived after the loss comes after the mark and is played,
    /// after the engine let go of the port's notes at the start of its next block. Every port
    /// has its own time of loss, so one port's loss does not take along what another sent.
    ///
    /// A loss from a full queue also has a mark in the queue itself, ahead of the first event
    /// that fitted again. That is its exact place even when the port's flag was raised after
    /// this callback read the flags (the queue was drained meanwhile and a new note got in): the
    /// mark is dealt with where it stands, and the flag, seen by the next callback, is known to
    /// be the same loss (`midi_loss_seen`) instead of ending the new note. The other way round,
    /// a loss told by the flag whose mark gets into the queue later is in the take once
    /// (`midi_flag_seen`). A mark is stamped with the time of its loss: when the port's last loss
    /// is later than that (the port overflowed, played on and was then closed), that later loss
    /// keeps its own mark.
    fn capture_midi(&mut self, callback: i64, speed: f64, pass: Pass) {
        let Some(feed) = &self.midi else { return };
        // The loss flags first, then the time they stand for: see `MidiFeed::take_lost`.
        let mut input_lost = feed.take_lost();
        let now = feed.clock();
        // A flag for a loss that was already met at its mark in the queue is not a new loss.
        // Losses are followed whenever a pass runs or may begin while the queue is read (the
        // transport is running): whether one is written to the take is decided for each, like
        // for an event, by when it happened (`TakeWriter::within`).
        let record = pass.record || pass.playing;
        // When each flagged port lost its input, by the place of its bit.
        let mut lost_time = [i64::MIN; 64];
        let flagged = input_lost;
        for bit in (0..64u8).filter(|b| flagged & (1u64 << b) != 0) {
            let seen = self.midi_loss_seen.get(usize::from(bit)).copied().unwrap_or(i64::MIN);
            let at = feed.lost_at(bit_port(bit));
            // Nor is one for a loss that was dealt with from an earlier flag: a port closed
            // while the callback was reading the queue is met there through the mark of its
            // overflow, and its own flag comes a callback later.
            let told = seen.max(self.midi_flag_seen.get(usize::from(bit)).copied().unwrap_or(i64::MIN));
            if at <= told {
                input_lost &= !(1u64 << bit);
                continue;
            }
            // The flag may stand for two losses: the queue overflowed, and the port was closed
            // later. The overflow comes first when nothing has told of it yet (not its mark in
            // the queue, not an earlier flag): it has its own time, and nothing of the port got
            // into the queue between the two.
            let overflow = feed.overflow_at(bit_port(bit));
            let at = if overflow > told { overflow.min(at) } else { at };
            if let Some(t) = lost_time.get_mut(usize::from(bit)) {
                *t = at;
            }
        }
        let per_us = self.session.sample_rate.as_f64() / 1e6 * speed;
        let frames = |since: i64| (now.saturating_sub(since).max(0) as f64 * per_us) as i64;
        // For the take, ages are counted up to when the transport stopped, if it has: the
        // playhead stands still since then, and the time gone by since is not part of an age.
        let take_now = now.min(pass.until);
        let take_frames = |since: i64| (take_now.saturating_sub(since).max(0) as f64 * per_us) as i64;
        self.midi_delay = callback;
        if input_lost != 0 {
            // What is already waiting from those ports came before the loss.
            self.midi_pending.retain(|(_, e)| input_lost & midi_port_bit(e.port) == 0);
            self.midi_lost |= input_lost;
        }
        let mut take = TakeWriter {
            feed,
            pos: pass.pos,
            looped: pass.looped,
            wraps: std::mem::take(&mut self.midi_wraps),
            running: pass.running,
            playing: pass.playing,
            begun: pass.begun,
            until: pass.until,
            stopped: pass.stopped,
        };
        // The lost ports whose mark is not in the take yet. Each goes in where its loss was.
        let mut marks = if record { input_lost } else { 0 };
        let mut unplayed = 0u64;
        while let Some((stamp, e)) = feed.next() {
            let age = frames(stamp);
            let take_age = take_frames(stamp);
            if e.status == midi::RecordedMidi::LOST {
                // The queue dropped events of this port here. What it sent before is above and
                // may lack its releases: it is not played, and the engine lets go of the port's
                // notes at its next block. What follows was sent after the loss and plays.
                let bit = midi_port_bit(e.port);
                let place = usize::from(e.port).min(63);
                // The port's flag told of this very loss before the mark got into the queue.
                let told = stamp <= self.midi_flag_seen.get(place).copied().unwrap_or(i64::MIN);
                // The port lost its input again later (it was closed after it played on): the
                // flag stands for that loss too, whose mark stays owed and goes in at its own
                // time.
                let again = feed.lost_at(e.port);
                if again <= stamp {
                    marks &= !bit;
                } else if input_lost & bit != 0
                    && let Some(t) = lost_time.get_mut(place)
                    && *t <= stamp
                {
                    // Dealt with in this callback (what the port sent up to it is not played,
                    // see below), at its own mark in the queue if it has one, else at the end.
                    // A loss the flag told of that is later than this mark keeps its own time:
                    // an overflow whose mark never got into the queue comes before the close.
                    *t = again;
                }
                if record && !told {
                    while let Some((other, at)) = next_mark(&lost_time, marks, stamp) {
                        take.lost(at, take_frames(at).min(callback).max(take_age), other);
                        flag_seen(&mut self.midi_flag_seen, other, at);
                        marks &= !other;
                    }
                    take.lost(stamp, take_age, bit);
                }
                self.midi_pending.retain(|(_, p)| bit & midi_port_bit(p.port) == 0);
                self.midi_lost |= bit;
                if let Some(seen) = self.midi_loss_seen.get_mut(place) {
                    *seen = (*seen).max(stamp);
                }
                continue;
            }
            if record {
                while let Some((bit, at)) = next_mark(&lost_time, marks, stamp) {
                    // Not older than this callback's own events, nor newer than this one.
                    take.lost(at, take_frames(at).min(callback).max(take_age), bit);
                    flag_seen(&mut self.midi_flag_seen, bit, at);
                    marks &= !bit;
                }
            }
            // Asked for every event: a pass may begin while the queue is being read.
            take.event(stamp, take_age, &e);
            // From before its port's loss: its release may be among what was lost.
            if input_lost & midi_port_bit(e.port) != 0 && stamp <= feed.lost_at(e.port) {
                continue;
            }
            if self.midi_pending.len() < self.midi_pending.capacity() {
                // Due a callback after it arrived, and not before what arrived ahead of it: the
                // list is in order of arrival, so its last entry is the latest due.
                let due = callback.saturating_sub(age).max(0);
                let due = self.midi_pending.last().map_or(due, |(last, _)| due.max(*last));
                self.midi_pending.push((due, e));
            } else {
                // More than one callback holds: this event is not played (it is recorded), and
                // its port lets go of its notes.
                unplayed |= midi_port_bit(e.port);
            }
        }
        if record {
            // Nothing arrived after these losses: their marks close the callback's events.
            while let Some((bit, at)) = next_mark(&lost_time, marks, i64::MAX) {
                take.lost(at, take_frames(at).min(callback), bit);
                flag_seen(&mut self.midi_flag_seen, bit, at);
                marks &= !bit;
            }
            take.flush();
        }
        // Every loss a flag told of was dealt with here, up to its time: the same loss told
        // again (by its mark in the queue, or by a flag raised while the queue was read) is
        // not news.
        for bit in (0..64u8).filter(|b| input_lost & (1u64 << b) != 0) {
            flag_seen(&mut self.midi_flag_seen, 1u64 << bit, lost_time.get(usize::from(bit)).copied().unwrap_or(i64::MIN));
        }
        self.midi_lost(unplayed);
    }

    /// Nothing plays live MIDI: let the queued events go, so that they do not sound late. Their
    /// releases go with them, so every port lets go of its notes when the engine runs again.
    /// (A take already has them: `capture_midi` wrote them down.)
    fn drop_midi(&mut self) {
        self.midi_pending.clear();
        self.midi_lost = u64::MAX;
    }

    /// Hand the engine the live MIDI events due in the next `n` frames.
    fn due_midi(&mut self, n: usize) {
        self.mix.midi.clear();
        // Ports that lost events let go of their notes at the start of this block.
        self.mix.midi_lost = std::mem::take(&mut self.midi_lost);
        let frames = i64::try_from(n).unwrap_or(i64::MAX);
        let out = &mut self.mix.midi;
        let mut lost = 0u64;
        self.midi_pending.retain_mut(|(due, e)| {
            if *due >= frames {
                *due -= frames;
                return true;
            }
            if out.len() >= out.capacity() {
                // The engine's list is full (it holds as much as `midi_pending`, so this does
                // not happen): treated like any other event that is not played.
                lost |= midi_port_bit(e.port);
                return false;
            }
            out.push(LiveMidi { offset: u32::try_from(*due).unwrap_or(0), ..*e });
            false
        });
        self.midi_lost(lost);
    }

    /// Render the next block at the session rate into `pending`.
    pub(crate) fn render_next(&mut self, quantum: usize) {
        let mut n = quantum.clamp(1, BLOCK);
        if self.pending_garbage.is_some() {
            for channel in &mut self.pending[..self.pending_channels] {
                channel[..n].fill(0.0);
            }
            self.pending_len = n;
            return;
        }
        if let Some(l) = self.looped
            && self.pos >= l.end
        {
            self.pos = l.start;
            if self.playing && self.recording {
                self.midi_wraps = self.midi_wraps.saturating_add(1);
            }
        }
        if let Some(l) = self.looped {
            n = n.min(usize::try_from((l.end - self.pos).max(1)).unwrap_or(BLOCK));
        } else if let Some(e) = self.end {
            if self.pos >= e {
                // A record pass is not over yet: the UI ends it. What was played up to here
                // still belongs to it.
                if self.playing && self.recording {
                    self.midi_stopped = Some(self.midi.as_ref().map_or(i64::MAX, |f| f.clock()));
                }
                self.playing = false;
                self.end = None;
                self.stopping = None;
                if let Some(at) = self.locating.take() {
                    self.pos = at;
                }
                self.out_gain = 1.0;
                self.shared.stop_fading.store(false, Ordering::Relaxed);
                self.shared.playing.store(false, Ordering::Relaxed);
                n = 0;
            } else {
                n = n.min(usize::try_from(e - self.pos).unwrap_or(BLOCK));
            }
        }
        if n == 0 {
            for c in &mut self.pending[..self.pending_channels] {
                c.iter_mut().for_each(|x| *x = 0.0);
            }
            self.pending_len = BLOCK;
            return;
        }
        let monitor_gain = f32::from_bits(self.shared.monitor_gain.load(Ordering::Relaxed));
        let monitor_enabled = self.shared.direct_monitor_enabled.load(Ordering::Relaxed) && monitor_gain > 0.0;
        if let Some(ring) = &self.input {
            let ch = ring.channels.load(Ordering::Relaxed).max(1).min(self.mix.input.len());
            self.mix.input_channels = ch;
            ring.pop_into(&mut self.mix.input[..ch], n, self.session.sample_rate.hz());
            let active = monitor_enabled
                && self.shared.feedback_protection.load(Ordering::Relaxed)
                && self.session.tracks.iter().any(|t| t.mixer.input_monitor);
            self.feedback_guard.update(&self.mix.input[..ch], n, self.session.sample_rate.hz(), active);
        } else {
            self.mix.input_channels = 0;
            self.feedback_guard.update(&[], 0, 1, false);
        }
        self.mix.monitor_gain = if !monitor_enabled {
            0.0
        } else if self.shared.feedback_protection.load(Ordering::Relaxed) {
            monitor_gain * self.feedback_guard.gain
        } else {
            monitor_gain
        };
        self.mix.monitor_use_rack = monitor_enabled && self.shared.monitor_use_rack.load(Ordering::Relaxed);
        self.due_midi(n);
        self.mix.monitor_only = !self.playing;
        self.mix.recording = self.recording;
        self.mix.render(&self.session, self.pos, n, &mut self.pending[..self.pending_channels]);
        self.send_garbage();
        self.pending_len = n;
        self.publish_meters();
        if self.playing {
            self.pos += n as i64;
            // A fading stop or locate keeps rendering, but the transport already reads its target.
            if self.stopping.is_none() && self.locating.is_none() {
                self.shared.position.store(self.pos, Ordering::Relaxed);
            }
        }
    }

    /// Playing as the transport reports it: a stop that is still fading out counts as stopped.
    fn transport_playing(&self) -> bool {
        self.playing && self.stopping.is_none()
    }

    /// A monitored input is live, so output fades would dip it.
    fn monitoring(&self) -> bool {
        (!self.output_shutdown || self.stopping.is_some())
            && (self.mix.live_midi_track.is_some()
                || self.midi_live()
                || (self.input.is_some() && self.session.tracks.iter().any(|t| t.mixer.input_monitor || t.mixer.record_arm)))
    }

    /// A keyboard plays through record-enabled and input-monitored MIDI and instrument tracks.
    fn midi_live(&self) -> bool {
        self.midi.as_ref().is_some_and(|f| f.connected() > 0)
            && self.session.tracks.iter().any(|t| matches!(t.kind, TrackKind::Instrument | TrackKind::Midi) && midi_thru(t))
    }

    /// Continue from `at`, dropping audio rendered for the old position and effect tails.
    fn jump_to(&mut self, at: Samples) {
        self.pos = at;
        self.pending_len = 0;
        self.read = 0.0;
        self.mix.reset();
    }

    /// End playback: what a stop does once its fade-out (if any) has played.
    fn finish_stop(&mut self) {
        self.playing = false;
        self.locating = None;
        self.end = None;
        self.looped = None;
        self.mix.reset();
        if let Some(at) = self.stopping.take() {
            self.pos = at;
        }
        self.out_gain = if self.output_shutdown { 0.0 } else { 1.0 };
        self.shared.stop_fading.store(false, Ordering::Relaxed);
    }

    /// Ramp the output gain one frame toward its target: down to silence while stopping (finishing
    /// the stop there) or locating, otherwise up to full level. Bounded per-frame work, no allocation.
    fn fade_frame(&mut self, frame: &mut [f32]) {
        if self.output_shutdown && self.stopping.is_none() {
            frame.fill(0.0);
            return;
        }
        let stopping = self.stopping.is_some();
        let down = stopping || self.locating.is_some();
        if !down && self.out_gain >= 1.0 {
            return;
        }
        let step = 1.0 / (self.device_rate * FADE_SECONDS).max(1.0) as f32;
        self.out_gain = if down { (self.out_gain - step).max(0.0) } else { (self.out_gain + step).min(1.0) };
        let gain = self.out_gain;
        frame.iter_mut().for_each(|x| *x *= gain);
        if stopping && gain <= 0.0 {
            self.finish_stop();
        }
    }

    /// Hand this block's meters to the UI without blocking: they are folded (max) into what the
    /// UI has not taken yet. If the UI holds the snapshot right now, they wait in `unsent`.
    pub(crate) fn publish_meters(&mut self) {
        self.unsent.accumulate(&self.mix.main_meter, &self.mix.meters);
        if let Ok(mut m) = self.shared.meters.try_lock() {
            m.accumulate(&self.unsent.main, &self.unsent.tracks);
            self.unsent.reset_levels();
        }
    }

    /// Fill an interleaved device buffer.
    pub(crate) fn fill(&mut self, out: &mut [f32], channels: usize) {
        #[cfg(not(feature = "plugin-hosts"))]
        if self.rx.overflowed() {
            self.playing = false;
            self.stopping = None;
            self.locating = None;
            self.shared.playing.store(false, Ordering::Relaxed);
            self.shared.stop_fading.store(false, Ordering::Relaxed);
            out.fill(0.0);
            return;
        }
        let channels = channels.max(1);
        let callback_frames = out.len() / channels;
        // The speed is read once: the callback renders at the speed it keeps for the ages of
        // the events the next one takes.
        let speed = self.speed();
        let step = self.step(speed);
        let callback = ((callback_frames as f64 * step).ceil() as i64).max(0);
        let age_speed = std::mem::replace(&mut self.midi_speed, speed);
        // A pass runs while playing and recording, and on through a transport stop until the
        // command that ends it. One the UI has begun during playback counts from when it began,
        // though the command that starts it is only read below.
        let running = self.recording && (self.playing || self.midi_stopped.is_some());
        let begun = self.midi.as_ref().is_some_and(|f| f.begin_pending());
        let pass = Pass {
            record: running || (self.playing && begun),
            running,
            playing: self.playing,
            begun,
            until: self.midi_stopped.unwrap_or(i64::MAX),
            stopped: self.midi_stopped.is_some(),
            pos: self.pos,
            looped: self.looped,
        };
        #[cfg(test)]
        if let Some(hook) = &mut self.before_capture {
            hook();
        }
        self.capture_midi(callback, age_speed, pass);
        #[cfg(test)]
        if let Some(hook) = &mut self.before_commands {
            hook();
        }
        self.drain();
        if let Some(ended) = self.midi_ended.take() {
            // A command ended the pass. What arrived after the queue was read above and before
            // that command belongs to the pass too: take it in as well, with the pass as it was,
            // and only then say that everything up to the stop is written down.
            // The device threads are kept out of the queue meanwhile, so that a message one
            // of them stamped before the Stop is in the queue by now and not put in after the
            // answer. (When one is in there this very moment and does not come out at once,
            // the answer is given without that: the audio thread does not wait.)
            let feed = self.midi.clone();
            let quiet = feed.as_ref().and_then(|f| f.hold_writers());
            // A pass that was started by a command of this same callback (while the transport
            // was running) is still that pass here, though it no longer waits to be started.
            let pass = Pass { begun: pass.begun || std::mem::take(&mut self.midi_started), ..pass };
            self.capture_midi(callback, age_speed, pass);
            if let Some(feed) = &feed {
                feed.capture_done(ended, pass.pos);
            }
            drop(quiet);
        }
        self.midi_started = false;
        // A command may have installed a session at another sample rate: the audio is rendered
        // at the rate that is there now, at the same speed.
        let step = self.step(speed);
        let midi_live = self.midi_live();
        let monitoring = self.monitoring();
        if !self.playing && !monitoring {
            self.drop_midi();
            out.iter_mut().for_each(|x| *x = 0.0);
            self.unsent.silence();
            if let Ok(mut m) = self.shared.meters.try_lock() {
                m.silence();
            }
            return;
        }
        let quantum = ((callback_frames as f64 * step).ceil() as usize).clamp(1, BLOCK);
        if !midi_live {
            self.drop_midi();
        }
        for frame in out.chunks_mut(channels) {
            let monitoring = monitoring && (!self.output_shutdown || self.stopping.is_some());
            while self.read >= self.pending_len as f64 {
                self.read -= self.pending_len as f64;
                if !self.playing && !monitoring {
                    break;
                }
                self.render_next(quantum);
                if self.pending_len == 0 {
                    break;
                }
            }
            let i0 = self.read.floor() as usize;
            let fr = (self.read - i0 as f64) as f32;
            let sounding = self.playing || monitoring;
            let nch = self.pending_channels;
            let sample = |c: usize| {
                let ch = self.pending.get(c);
                let a = ch.and_then(|v| v.get(i0)).copied().unwrap_or(0.0);
                // `pending` is BLOCK long; only `pending_len` frames are valid. Hold the last one at the edge.
                let b = if i0 + 1 < self.pending_len { ch.and_then(|v| v.get(i0 + 1)).copied().unwrap_or(a) } else { a };
                a * (1.0 - fr) + b * fr
            };
            write_frame(frame, channels, nch, sounding, &self.fold, sample);
            self.speaker_guard.process(frame, self.device_rate, self.shared.speaker_protection.load(Ordering::Relaxed));
            self.fade_frame(frame);
            self.read += step;
            if self.out_gain <= 0.0
                && let Some(at) = self.locating.take()
            {
                // Silent at the old position: the next frame renders from the new one.
                self.jump_to(at);
            }
        }
    }
}

/// A port that the bit at place `bit` of a lost-ports mask ([`midi_port_bit`]) stands for. The
/// last bit stands for the ports without an index, which share one time of loss.
fn bit_port(bit: u8) -> u8 {
    if bit >= 63 { u8::MAX } else { bit }
}

/// Of the lost ports in `marks` ([`midi_port_bit`]), the one that lost its input first
/// (`lost_time`, by the place of each port's bit), if that was before `before` (or at any time,
/// for `i64::MAX`): its bit and the time.
fn next_mark(lost_time: &[i64; 64], marks: u64, before: i64) -> Option<(u64, i64)> {
    (0..64u8)
        .filter(|b| marks & (1u64 << b) != 0)
        .map(|b| (1u64 << b, lost_time.get(usize::from(b)).copied().unwrap_or(i64::MIN)))
        .filter(|(_, at)| *at < before || before == i64::MAX)
        .min_by_key(|(_, at)| *at)
}

/// Note in `seen` (by the place of each port's bit) that the loss at `at` of the ports in `bits`
/// was dealt with from the ports' flags.
fn flag_seen(seen: &mut [i64; 64], bits: u64, at: i64) {
    for (bit, seen) in seen.iter_mut().enumerate() {
        if bits & (1u64 << bit) != 0 {
            *seen = (*seen).max(at);
        }
    }
}

/// The record pass as a callback finds it, before it reads its commands: what the MIDI that
/// arrived until then is written down with.
#[derive(Clone, Copy)]
struct Pass {
    /// A pass is running, or one was begun that the transport is running for.
    record: bool,
    /// A pass is running: recording, and playing or stopped with the pass still open.
    running: bool,
    /// The transport is running: a pass that is begun now (also while the queue is being read)
    /// records from when it began.
    playing: bool,
    /// A pass was begun for the running transport when the callback started, or by one of its
    /// commands.
    begun: bool,
    /// Entries stamped later than this are from after the transport stopped by itself.
    until: i64,
    /// The transport has stopped: the playhead stands where the pass ends.
    stopped: bool,
    /// The playhead at the start of the callback.
    pos: Samples,
    looped: Option<Range>,
}

/// Writes one callback's MIDI into the take: gives each entry its timeline position and says
/// where loop recording went round.
struct TakeWriter<'a> {
    feed: &'a midi::MidiFeed,
    /// The playhead at the start of this callback.
    pos: Samples,
    looped: Option<Range>,
    /// Times the loop went round since the last callback, not yet written to the take.
    wraps: u8,
    /// A pass is running.
    running: bool,
    /// The transport is running: a pass begun meanwhile records from when it began.
    playing: bool,
    /// A pass was begun for the running transport, as far as the callback saw.
    begun: bool,
    /// Entries stamped later than this are not part of it either (the transport stopped then).
    until: i64,
    /// The playhead stands where the pass ends.
    stopped: bool,
}

impl TakeWriter<'_> {
    /// Whether an entry stamped `stamp` is part of the take: not from before the pass began, nor
    /// from after it was ended. The end is asked for every entry: a Stop may come while the
    /// queue is being read.
    fn within(&self, stamp: i64) -> bool {
        // Whether a pass was begun first, then when: the time is stored before the pass counts
        // as begun, so a pass seen as begun here has its own start time.
        let on = self.running || (self.playing && (self.begun || self.feed.begin_pending()));
        on && stamp >= self.feed.record_from() && stamp <= self.until.min(self.feed.record_until())
    }

    /// Write down the event `e`, stamped `stamp`, that arrived `age` session frames ago.
    fn event(&mut self, stamp: i64, age: i64, e: &LiveMidi) {
        if self.within(stamp) {
            let at = self.at(age);
            self.feed.record(at, e);
        }
    }

    /// Write down that the ports in `bits` lost input at the time `stamp`, `age` session frames
    /// ago.
    fn lost(&mut self, stamp: i64, age: i64, bits: u64) {
        if self.within(stamp) {
            let at = self.at(age);
            self.feed.record_lost(at, bits);
        }
    }

    /// The timeline position of what happened `age` session frames ago. Ages only get smaller
    /// from one call to the next.
    ///
    /// When the loop went round since the last callback (a short loop: perhaps several times),
    /// the entry belongs to the round it arrived in: as many rounds back as its age reaches
    /// behind the start of the loop. The rounds before that one are said to the take ahead of
    /// the entry, the rest after it, so that two entries a round apart have one mark between
    /// them however often the loop went round in this callback.
    fn at(&mut self, age: i64) -> Samples {
        let at = self.pos.saturating_sub(age.max(0));
        let Some(l) = self.looped else {
            // A pass that is being ended stops at the playhead, and its range ends there: what
            // was played just before the Stop is the last thing inside it, not the first thing
            // outside.
            let ending = self.stopped || self.feed.record_until() != i64::MAX;
            return if ending { at.min(self.pos.saturating_sub(1)) } else { at };
        };
        let len = l.len().max(1);
        let back = if self.wraps == 0 || at >= l.start {
            0
        } else {
            // Rounds between this entry and now. One from before every round counted here
            // stays at the start of the oldest of them.
            let rounds = l.start.saturating_sub(at).saturating_add(len - 1) / len;
            u8::try_from(rounds).unwrap_or(u8::MAX).min(self.wraps)
        };
        self.wrapped(self.wraps - back);
        self.wraps = back;
        let at = if back > 0 { at.saturating_add(i64::from(back).saturating_mul(len)).max(l.start) } else { at };
        // The playhead stands at the end of the loop until the next block takes it round (and
        // stays there if the pass is stopped first): what is played now is the last thing of
        // this round, not the first of a round that may never start.
        if at >= l.end { l.end.saturating_sub(1).max(l.start) } else { at }
    }

    /// Say that the loop went round `rounds` times. Two marks stand for any more: a note held
    /// that long covers the whole loop either way.
    fn wrapped(&mut self, rounds: u8) {
        for _ in 0..rounds.min(2) {
            self.feed.record_wrap(self.looped.map_or(self.pos, |l| l.end));
        }
    }

    /// Say that the loop went round, for the rounds no entry was written in.
    fn flush(&mut self) {
        let rounds = std::mem::take(&mut self.wraps);
        self.wrapped(rounds);
    }
}

/// Write one device frame from `nch` rendered channels: fold surround to stereo (a mono device
/// averages the two sides), or copy the channels straight through. `sample(c)` is channel `c`.
fn write_frame(frame: &mut [f32], channels: usize, nch: usize, sounding: bool, fold: &[(f32, f32)], sample: impl Fn(usize) -> f32) {
    if channels < nch {
        // Fold surround to stereo first; a mono device averages the two sides.
        let (mut l, mut r) = (0.0f32, 0.0f32);
        if sounding {
            if nch == 2 {
                (l, r) = (sample(0), sample(1));
            } else {
                for (c, (gl, gr)) in fold.iter().enumerate().take(nch) {
                    let v = sample(c);
                    l += v * gl;
                    r += v * gr;
                }
            }
        }
        for (c, o) in frame.iter_mut().enumerate() {
            *o = match c {
                0 if channels == 1 => out_sample(0.5 * l + 0.5 * r),
                0 => out_sample(l),
                1 => out_sample(r),
                _ => 0.0,
            };
        }
    } else {
        for (c, o) in frame.iter_mut().enumerate() {
            *o = if c < nch.max(1) && sounding { out_sample(sample(c)) } else { 0.0 };
        }
    }
}

/// Clamp to the device range, mapping NaN and infinities to silence.
fn out_sample(v: f32) -> f32 {
    if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 }
}

/// UI-thread bookkeeping of the third-party instances the audio thread holds.
pub(crate) struct Side {
    /// What was last created for each slot: (plugin id, channels, created ok).
    pub(crate) shadow: HashMap<(TrackId, usize), (String, usize, bool)>,
    /// Session sample rate the instances were prepared for.
    rate: f32,
    /// Editor handles of the live instances.
    pub(crate) editors: HashMap<(TrackId, usize), Box<dyn PluginEditor>>,
    /// State readers of the live instances.
    pub(crate) states: BTreeMap<(TrackId, usize), Box<dyn PluginStateReader>>,
    /// Instances that refused their stored state: saves keep that state until the plugin's editor
    /// is opened.
    pub(crate) refused: HashSet<(TrackId, usize)>,
    garbage: MpscReceiver<Vec<Box<dyn Plugin>>>,
    old_sessions: Option<ReturnReceiver<RetiredSession>>,
}

/// Control-only handles staged before enqueue, committed only when the graph
/// command is accepted. A full queue must not replace the active save/editor
/// registry with handles for processors which never reached the callback.
pub(crate) struct PreparedRegistration {
    rate: f32,
    shadow: HashMap<(TrackId, usize), (String, usize, bool)>,
    editors: HashMap<(TrackId, usize), Box<dyn PluginEditor>>,
    states: BTreeMap<(TrackId, usize), Box<dyn PluginStateReader>>,
}

impl Side {
    pub(crate) fn new(rate: f32, garbage: MpscReceiver<Vec<Box<dyn Plugin>>>) -> Side {
        Side { shadow: HashMap::new(), rate, editors: HashMap::new(), states: BTreeMap::new(), refused: HashSet::new(), garbage, old_sessions: None }
    }

    /// Drops retired instances (closing their editors first, inside the plugin's drop) and
    /// replaced session snapshots.
    pub(crate) fn collect_garbage(&mut self) {
        while let Ok(g) = self.garbage.try_recv() {
            for p in g {
                log::debug!("plugin instance released: {}", p.info().name);
                drop(p);
            }
        }
        if let Some(rx) = &mut self.old_sessions {
            while let Ok(old) = rx.try_recv() {
                drop(old);
            }
        }
    }

    pub(crate) fn return_old_sessions(&mut self, tx: &Sender<Cmd>) {
        let (otx, orx) = return_channel(OLD_SESSIONS);
        self.old_sessions = Some(orx);
        let _ = tx.send(Cmd::OldSessions(otx));
    }

    pub(crate) fn forget(&mut self, key: (TrackId, usize)) {
        self.shadow.remove(&key);
        self.states.remove(&key);
        self.refused.remove(&key);
        if let Some(mut e) = self.editors.remove(&key) {
            e.close();
        }
    }
}

pub(crate) fn take_meter_snapshot(source: &mut MeterSnapshot, out: &mut MeterSnapshot) {
    if !source.fresh {
        // No block since the last take: keep the readings, but not those of deleted tracks.
        out.tracks.retain(|id, _| source.tracks.contains_key(id));
        return;
    }
    copy_meter_snapshot(source, out);
    source.reset_levels();
}

pub(crate) fn copy_meter_snapshot(source: &MeterSnapshot, out: &mut MeterSnapshot) {
    out.tracks.retain(|id, _| source.tracks.contains_key(id));
    for (id, meter) in &source.tracks {
        out.tracks.entry(*id).or_default().copy_from(meter);
    }
    out.main.copy_from(&source.main);
}

/// Shape the shared meter snapshot for `session` on the control thread before the callback renders
/// it, so the audio thread never inserts or removes entries: deleted tracks are dropped here and new
/// ones added, while the levels not yet taken stay.
pub(crate) fn prepare_meter_layout(shared: &Shared, session: &Session) {
    shared.meters.lock().unwrap_or_else(PoisonError::into_inner).shape(session);
}

impl Side {
    /// Extract control-only handles without changing the active registry.
    pub(crate) fn prepare_registration(session: &Session, instances: &mut [PreparedInstance]) -> PreparedRegistration {
        let mut registration = PreparedRegistration {
            rate: session.sample_rate.as_f64() as f32,
            shadow: HashMap::new(),
            editors: HashMap::new(),
            states: BTreeMap::new(),
        };
        for instance in instances {
            let key = (instance.track, instance.slot);
            if let Some(mut editor) = instance.plugin.editor() {
                let _ = editor.state_changed();
                registration.editors.insert(key, editor);
            }
            if let Some(reader) = instance.plugin.state_reader() {
                registration.states.insert(key, reader);
            }
            registration.shadow.insert(key, (instance.id.clone(), instance.ch, true));
        }
        registration
    }

    pub(crate) fn register_prepared(&mut self, registration: PreparedRegistration) {
        let stale: Vec<_> = self.shadow.keys().copied().collect();
        for key in stale {
            self.forget(key);
        }
        self.rate = registration.rate;
        self.shadow = registration.shadow;
        self.editors = registration.editors;
        self.states = registration.states;
    }

    pub(crate) fn capture_states(&mut self) -> PluginStates {
        self.states.iter_mut().filter(|(k, _)| !self.refused.contains(*k)).filter_map(|(&(t, slot), r)| Some((t, slot, r.save_state()?))).collect()
    }

    pub(crate) fn changed_states(&mut self) -> Vec<(TrackId, usize)> {
        self.editors.iter_mut().filter_map(|(k, e)| e.state_changed().then_some(*k)).collect()
    }

    pub(crate) fn capture_states_of(&mut self, slots: &[(TrackId, usize)]) -> PluginStates {
        self.states
            .iter_mut()
            .filter(|(k, _)| !self.refused.contains(*k) && slots.contains(k))
            .filter_map(|(&(t, slot), r)| Some((t, slot, r.save_state()?)))
            .collect()
    }

    /// A plugin that marks its state changed while it loads or restores it hasn't changed.
    pub(crate) fn add_editor(&mut self, key: (TrackId, usize), mut e: Box<dyn PluginEditor>) {
        let _ = e.state_changed();
        self.editors.insert(key, e);
    }

    pub(crate) fn open_editor(&mut self, key: (TrackId, usize)) -> Result<(), String> {
        let e = self.editors.get_mut(&key).ok_or_else(|| "this plugin has no editor (or it is not loaded)".to_string())?;
        e.open()?;
        self.refused.remove(&key);
        Ok(())
    }

    /// Creates the third-party instances `s` needs that the audio thread does not have yet.
    pub(crate) fn prepare(&mut self, s: &Session) -> Vec<PreparedInstance> {
        self.collect_garbage();
        let sr = s.sample_rate.as_f64() as f32;
        if (sr - self.rate).abs() > 0.5 {
            // The audio thread rebuilds its engine: everything is created anew.
            let keys: Vec<(TrackId, usize)> = self.shadow.keys().copied().collect();
            for k in keys {
                self.forget(k);
            }
            self.rate = sr;
        }
        let specs = soundcraft_mix::instance_specs(s);
        let stale: Vec<(TrackId, usize)> = self.shadow.keys().filter(|k| !specs.iter().any(|x| (x.track, x.slot) == **k)).copied().collect();
        for k in stale {
            self.forget(k);
        }
        let mut out = Vec::new();
        for spec in specs {
            let key = (spec.track, spec.slot);
            if self.shadow.get(&key).is_some_and(|(id, ch, _)| *id == spec.id && *ch == spec.ch) {
                continue;
            }
            self.forget(key);
            let made = soundcraft_mix::create_instance(&spec.id, spec.state.as_deref(), sr, BLOCK, spec.ch);
            log::debug!("plugin instance for {:?} slot {}: {} ({} ch, created: {})", spec.track, spec.slot, spec.id, spec.ch, made.is_some());
            self.shadow.insert(key, (spec.id.clone(), spec.ch, made.is_some()));
            if let Some(soundcraft_mix::NewInstance { mut plugin, refused_state }) = made {
                if let Some(e) = plugin.editor() {
                    self.add_editor(key, e);
                }
                if let Some(r) = plugin.state_reader() {
                    self.states.insert(key, r);
                }
                if refused_state {
                    self.refused.insert(key);
                }
                out.push(PreparedInstance { track: spec.track, slot: spec.slot, id: spec.id, ch: spec.ch, plugin });
            }
        }
        out
    }
}

/// ITU stereo fold-down gains for each main channel of a session.
fn fold_gains(s: &Session) -> [(f32, f32); MAX_CHANNELS] {
    let mut g = [(0.0, 0.0); MAX_CHANNELS];
    let f = s.main_format();
    let sp = f.speakers();
    if sp.len() == f.channels() {
        for (o, x) in g.iter_mut().zip(sp.iter()) {
            *o = itu_stereo_fold(*x);
        }
    } else {
        // Ambisonics: W only, at -3 dB per side.
        g[0] = (std::f32::consts::FRAC_1_SQRT_2, std::f32::consts::FRAC_1_SQRT_2);
    }
    g
}

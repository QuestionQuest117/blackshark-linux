use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use blackshark_device::{self as device, HidIo};
use blackshark_protocol::{cmd, Report};

use crate::config::Config;
use crate::state::SharedState;

// ---------------------------------------------------------------------------
// Public command API
// ---------------------------------------------------------------------------

pub struct BatteryState {
    pub percentage: u8,
    pub charging: bool,
}

/// What happened to a setting the device did not reject.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOutcome {
    Applied,
    /// The link was down or not stable yet: nothing (more) was written. The value is
    /// kept and sent with the restore once the link is stable.
    Held,
}

pub enum HidCommand {
    SetSidetone {
        level: u8,
        reply: oneshot::Sender<Result<SetOutcome>>,
    },
    GetBattery {
        reply: oneshot::Sender<Result<BatteryState>>,
    },
    SetAnc {
        enabled: bool,
        level: u8,
        reply: oneshot::Sender<Result<SetOutcome>>,
    },
    SetPowerSavings {
        minutes: u8,
        reply: oneshot::Sender<Result<SetOutcome>>,
    },
    SetEq {
        preset: u8,
        reply: oneshot::Sender<Result<SetOutcome>>,
    },
    /// Sent after a config change was saved — reads the settings back to check they took.
    VerifyConfig,
    /// Periodic wakeup sent by a tokio timer — drives reconnect + battery poll.
    Tick,
}

// ---------------------------------------------------------------------------
// Actor entry point
// ---------------------------------------------------------------------------

/// How often to check a stable link (battery read). This bounds how long `Connected`
/// can be wrong after a dropout that no setting change ran into.
const LINK_CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// Longest pause between checks of a dongle that does not answer at all.
const SILENT_BACKOFF_MAX: Duration = Duration::from_secs(60);

/// After the RF link comes up the headset ACKs Set commands but throws them
/// away for the first few seconds (measured on the V3 Pro Xbox: a restore sent
/// 37 ms after "headset connected" reads back as untouched, the same writes
/// 20 s later stick). So settings are only written once the link has answered
/// every check for this long; the restore is then verified against the device
/// read-back and retried when it did not take.
const RESTORE_SETTLE: Duration = Duration::from_secs(6);
const RESTORE_RETRY: Duration = Duration::from_secs(4);
const RESTORE_ATTEMPTS: u8 = 3;

/// An outage at least this long counts as the headset having been powered off, since it
/// does not say so itself. Anything shorter is treated as a dropout.
const POWER_OFF_MIN: Duration = Duration::from_secs(30);

/// How long the EQ refresh stays on the other preset.
const EQ_REFRESH_PAUSE: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 1 });

/// Notes presses of the headset's EQ button among everything read from the device, so
/// none is lost to a command that skips it while waiting for its reply.
struct EqButtonTap {
    io: Box<dyn HidIo>,
    /// The latest preset the button selected, until someone takes it.
    pressed: Rc<Cell<Option<u8>>>,
}

impl HidIo for EqButtonTap {
    fn write(&self, data: &[u8]) -> hidapi::HidResult<usize> {
        self.io.write(data)
    }

    fn read_timeout(&self, buf: &mut [u8], timeout: i32) -> hidapi::HidResult<usize> {
        let n = self.io.read_timeout(buf, timeout)?;
        if let Some(preset) = eq_button_preset(&buf[..n]) {
            self.pressed.set(Some(preset));
        }
        Ok(n)
    }

    fn product_id(&self) -> hidapi::HidResult<u16> {
        self.io.product_id()
    }
}

/// The preset announced by a report, if it is the headset's EQ button.
fn eq_button_preset(r: &[u8]) -> Option<u8> {
    (r.len() == blackshark_protocol::REPORT_LEN
        && r[10] == cmd::EQ_BUTTON_CLASS
        && r[11] == cmd::PUSH_SUB
        && r[12] == cmd::EQ_BUTTON_ID
        && r[13] < cmd::EQ_PRESET_COUNT)
        .then(|| r[13])
}

type OpenFn = Box<dyn FnMut() -> Result<Box<dyn HidIo>>>;

/// Spawn the HID actor on a dedicated OS thread.
///
/// `HidDevice` is not `Send`, so all HID I/O stays on this thread.
/// Communication with async callers is via the mpsc channel + oneshot replies.
pub fn spawn(
    mut rx: mpsc::Receiver<HidCommand>,
    state_tx: watch::Sender<SharedState>,
    config_tx: watch::Sender<Config>,
) {
    std::thread::Builder::new()
        .name("hid-actor".into())
        .spawn(move || {
            let open = Box::new(|| Ok(Box::new(device::open()?) as Box<dyn HidIo>));
            let mut actor = Actor::new(open, state_tx, config_tx);
            let (start, start_uptime) = (Instant::now(), uptime());
            while let Some(cmd) = rx.blocking_recv() {
                // `Instant` stands still while the computer sleeps; the uptime does not.
                let now = match (start_uptime, uptime()) {
                    (Some(a), Some(b)) => start + b.saturating_sub(a),
                    _ => Instant::now(),
                };
                actor.handle(cmd, now);
            }
        })
        .expect("failed to spawn hid-actor thread");
}

/// Time since boot, including time spent asleep.
fn uptime() -> Option<Duration> {
    let text = std::fs::read_to_string("/proc/uptime").ok()?;
    let secs = text.split_whitespace().next()?.parse().ok()?;
    Duration::try_from_secs_f64(secs).ok()
}

/// The wireless link as seen through battery reads. Settings are only written in `Stable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Link {
    Down,
    /// Answering again, but not for long enough to trust it with writes.
    Settling {
        since: Instant,
    },
    Stable,
}

struct Actor {
    open: OpenFn,
    open_err_logged: bool,
    dev: Option<Box<dyn HidIo>>,
    state_tx: watch::Sender<SharedState>,
    /// The saved config, for changes made on the headset itself.
    config_tx: watch::Sender<Config>,
    /// What the user last chose, including settings held while the link was down.
    config: Config,
    link: Link,
    /// Time of the command being handled.
    now: Instant,
    last_tick: Instant,
    next_check: Instant,
    /// Failed checks since the link was last up.
    misses: u32,
    restore_at: Option<Instant>,
    restore_left: u8,
    /// Settings written since they were last read back.
    unverified: Vec<&'static str>,
    /// The headset may hold a half-written EQ or miss a held change, so the next restore
    /// must send the preset even if it is 0 (normally left alone).
    eq_pending: bool,
    eq_pressed: Rc<Cell<Option<u8>>>,
    /// The other preset of an EQ refresh, until the headset is back on the user's.
    eq_detour: Option<u8>,
    /// When the link was lost; `None` until the first outage.
    down_since: Option<Instant>,
    /// The headset was powered on and still needs its EQ refresh.
    refresh_due: bool,
}

impl Actor {
    fn new(
        open: OpenFn,
        state_tx: watch::Sender<SharedState>,
        config_tx: watch::Sender<Config>,
    ) -> Self {
        let config = config_tx.borrow().clone();
        let now = Instant::now();
        Self {
            open,
            open_err_logged: false,
            dev: None,
            state_tx,
            config_tx,
            config,
            link: Link::Down,
            now,
            last_tick: now,
            next_check: now,
            misses: 0,
            restore_at: None,
            restore_left: 0,
            unverified: Vec::new(),
            eq_pending: false,
            eq_pressed: Rc::default(),
            eq_detour: None,
            down_since: None,
            refresh_due: false,
        }
    }

    fn handle(&mut self, cmd: HidCommand, now: Instant) {
        self.now = now;
        match cmd {
            HidCommand::Tick => self.tick(),

            HidCommand::SetSidetone { level, reply } => {
                info!(level, "set_sidetone");
                let result = self.set(
                    "sidetone",
                    |d| set_sidetone(d, level),
                    |c| c.sidetone = level,
                    |s| s.sidetone = level,
                );
                let _ = reply.send(result);
            }

            HidCommand::SetAnc {
                enabled,
                level,
                reply,
            } => {
                info!(enabled, level, "set_anc");
                let result = self.set(
                    "anc",
                    |d| set_anc(d, enabled, level),
                    |c| {
                        c.anc_enabled = enabled;
                        c.anc_level = level;
                    },
                    |s| {
                        s.anc_enabled = enabled;
                        s.anc_level = level;
                    },
                );
                let _ = reply.send(result);
            }

            HidCommand::SetPowerSavings { minutes, reply } => {
                info!(minutes, "set_power_savings");
                let result = self.set(
                    "power_savings",
                    |d| set_power_savings(d, minutes),
                    |c| c.power_savings_minutes = minutes,
                    |s| s.power_savings_minutes = minutes,
                );
                let _ = reply.send(result);
            }

            HidCommand::SetEq { preset, reply } => {
                info!(preset, "set_eq");
                let _ = reply.send(self.set_eq(preset));
            }

            HidCommand::GetBattery { reply } => {
                info!("get_battery");
                let result = if self.link == Link::Down {
                    Err(anyhow::anyhow!("headset not connected"))
                } else {
                    self.poll_battery()
                };
                match &result {
                    Ok(b) => info!(
                        percentage = b.percentage,
                        charging = b.charging,
                        "get_battery ok"
                    ),
                    Err(e) => warn!("get_battery failed: {e}"),
                }
                let _ = reply.send(result);
            }

            HidCommand::VerifyConfig => {
                // A pending restore verifies the config itself.
                if self.link != Link::Stable || self.restore_at.is_some() {
                    return;
                }
                // Only what we wrote: the rest may have been changed on the headset itself.
                let written = std::mem::take(&mut self.unverified);
                let matched = self.sync_from_device(&written);
                if !matched && !written.is_empty() && self.link == Link::Stable {
                    warn!("the headset did not keep the new settings; restoring them");
                    self.schedule_restore(RESTORE_RETRY);
                }
            }
        }
    }

    fn tick(&mut self) {
        let last_tick = std::mem::replace(&mut self.last_tick, self.now);
        if self.now - last_tick >= POWER_OFF_MIN && self.link != Link::Down {
            // Whatever the headset did in the meantime went unseen.
            info!("the computer was asleep, checking the link again");
            self.link = Link::Down;
            self.restore_at = None;
            self.misses = 0;
            self.down_since = Some(last_tick);
            self.next_check = self.now;
        }
        if self.dev.is_none() {
            self.try_open();
        }
        // Costs no write, and notices an unplugged dongle right away.
        match self.dev.as_deref().map(device::drain) {
            None => return,
            Some(Err(e)) => return self.link_failed(&e),
            // Something is talking again: don't sit out the rest of the backoff.
            Some(Ok(n)) if n > 0 && self.link == Link::Down => self.next_check = self.now,
            Some(Ok(_)) => {}
        }
        if self.link != Link::Down {
            self.follow_eq_button();
        }

        let restore_due = self.restore_at.is_some_and(|at| self.now >= at);
        let settling = matches!(self.link, Link::Settling { .. });
        if (restore_due || settling || self.now >= self.next_check) && self.poll_battery().is_err()
        {
            return;
        }
        // Not `restore_due`: the poll may just have found the link stable.
        if self.restore_at.is_some_and(|at| self.now >= at) {
            self.restore();
        }
    }

    /// Open the dongle's hidraw control interface.
    /// Does NOT wait for the wireless RF link — battery reads detect that. Open failures
    /// are logged once per outage (a missing device is normal; a permission error is not).
    fn try_open(&mut self) {
        match (self.open)() {
            Err(e) => {
                if !self.open_err_logged {
                    warn!("cannot open dongle: {e:#}");
                    self.open_err_logged = true;
                }
            }
            Ok(d) => {
                self.open_err_logged = false;
                info!("dongle opened, waiting for wireless link");
                self.dev = Some(Box::new(EqButtonTap {
                    io: d,
                    pressed: self.eq_pressed.clone(),
                }));
                self.misses = 0;
                // Probe the new handle now; the old schedule may be a minute away.
                self.next_check = self.now;
            }
        }
    }

    // -- link tracking ------------------------------------------------------

    /// Read the battery, which doubles as the link check, and move the link state along.
    fn poll_battery(&mut self) -> Result<BatteryState> {
        let Some(d) = self.dev.as_deref() else {
            anyhow::bail!("headset not connected");
        };
        let b = match query_battery(d) {
            Ok(b) => b,
            Err(e) => {
                self.link_failed(&e);
                return Err(e);
            }
        };
        debug!(
            percentage = b.percentage,
            charging = b.charging,
            link = ?self.link,
            "battery poll"
        );
        self.next_check = self.now + LINK_CHECK_INTERVAL;
        self.misses = 0;
        match self.link {
            Link::Down => {
                let firmware = query_firmware(d)
                    .inspect_err(|e| warn!("firmware version read failed: {e:#}"))
                    .unwrap_or_default();
                info!(percentage = b.percentage, firmware, "headset connected");
                info!(
                    delay_secs = RESTORE_SETTLE.as_secs(),
                    "holding settings until the link has settled"
                );
                if let Some(preset) = self.eq_pressed.take() {
                    // Could be the headset announcing its power-on default.
                    info!(preset, "ignoring EQ preset announced while connecting");
                }
                let outage = self.down_since.map(|t| self.now - t);
                if outage.is_none_or(|o| o >= POWER_OFF_MIN) {
                    self.refresh_due = true;
                }
                info!(
                    outage_secs = outage.map(|o| o.as_secs()),
                    eq_refresh = self.refresh_due,
                    "{}",
                    if self.refresh_due {
                        "treating this as a headset power-on"
                    } else {
                        "treating this as the end of a dropout"
                    }
                );
                self.link = Link::Settling { since: self.now };
                self.state_tx.send_modify(|s| s.firmware_version = firmware);
            }
            Link::Settling { since } if self.now >= since + RESTORE_SETTLE => {
                info!("link is stable");
                self.link = Link::Stable;
                self.schedule_restore(Duration::ZERO);
            }
            _ => {}
        }
        self.state_tx.send_modify(|s| {
            s.connected = true;
            s.battery_pct = b.percentage;
            s.charging = b.charging;
        });
        Ok(b)
    }

    /// The headset did not answer (properly): stop writing until it is stable again.
    fn link_failed(&mut self, e: &anyhow::Error) {
        // Only a hidapi I/O error means the dongle is gone. Anything else (bad status,
        // odd payload) is the dongle talking to us, so keep the handle — and always log
        // it, it's diagnostic.
        let io_error = is_io_error(e);
        if !io_error && !is_link_down(e) {
            warn!("unexpected battery poll response: {e:#}");
        }
        let was_up = self.link != Link::Down;
        let attempt = if was_up { 1 } else { self.misses + 1 };
        debug!(attempt, error = %e, "battery poll failed");
        // On the first failure and periodically after, ask the dongle itself whether it
        // is alive — this separates "headset off / not linked" from "dongle stuck" in
        // the log.
        if !io_error && (attempt == 1 || attempt.is_multiple_of(12)) {
            if let Some(d) = self.dev.as_deref() {
                log_dongle_probe(d, attempt);
            }
        }

        self.link = Link::Down;
        self.restore_at = None;
        self.state_tx.send_modify(|s| s.connected = false);
        if was_up {
            self.misses = 0;
            self.down_since = Some(self.now);
            warn!("headset disconnected: {e:#}; holding settings until the link is stable again");
        } else {
            self.misses += 1;
            if self.misses == 1 || self.misses.is_multiple_of(12) {
                info!(
                    attempt = self.misses,
                    error = %e,
                    "waiting for headset (is it powered on and paired to the dongle?)"
                );
            }
        }

        if io_error {
            warn!("dongle I/O error, closing handle: {e:#}");
            self.dev = None;
        } else if was_up || e.downcast_ref::<NoHeadsetLinked>().is_some() {
            self.next_check = self.now; // the dongle answers for itself, so every tick is fine
        } else {
            let wait = silent_backoff(self.misses);
            self.next_check = self.now + wait;
            debug!(wait_secs = wait.as_secs_f32(), "backing off");
        }
    }

    // -- settings -----------------------------------------------------------

    /// Run one settings exchange. When it fails, a battery read tells a lost link from a
    /// command the headset merely rejects or ignores.
    fn exchange<T>(&mut self, f: impl FnOnce(&dyn HidIo) -> Result<T>) -> Result<T> {
        let Some(d) = self.dev.as_deref() else {
            anyhow::bail!("headset not connected");
        };
        let result = f(d);
        match &result {
            Err(e) if is_io_error(e) => self.link_failed(e),
            Err(e) => {
                debug!("command failed, checking the link: {e:#}");
                let _ = self.poll_battery();
            }
            Ok(_) => {}
        }
        result
    }

    /// Write a setting the user changed, or hold it for the next restore when the link
    /// is not stable or drops during the write.
    fn set(
        &mut self,
        name: &'static str,
        write: impl FnOnce(&dyn HidIo) -> Result<()>,
        update_config: impl FnOnce(&mut Config),
        update_state: impl FnOnce(&mut SharedState),
    ) -> Result<SetOutcome> {
        // The last check may be old, so make sure the headset is there before writing.
        if self.link == Link::Stable && self.poll_battery().is_ok() {
            match self.exchange(write) {
                Ok(()) => {
                    info!("set_{name} ok");
                    self.unverified.push(name);
                    update_config(&mut self.config);
                    self.state_tx.send_modify(update_state);
                    return Ok(SetOutcome::Applied);
                }
                Err(e) if self.link == Link::Stable => {
                    warn!("set_{name} failed: {e:#}");
                    return Err(e);
                }
                Err(e) => warn!("link lost while writing {name}: {e:#}"),
            }
        }
        info!("holding {name} until the link is stable");
        update_config(&mut self.config);
        Ok(SetOutcome::Held)
    }

    fn set_eq(&mut self, preset: u8) -> Result<SetOutcome> {
        let touched = Cell::new(false);
        let mut result = self.set(
            "eq",
            |d| set_eq_preset(d, preset, &touched),
            |c| c.eq_preset = preset,
            |s| s.eq_preset = preset,
        );
        if result.is_err() && touched.get() {
            // The link blinked: the headset answers again but has only part of the preset.
            warn!("EQ preset {preset} was only partly written; sending all of it again");
            self.config.eq_preset = preset;
            self.schedule_restore(RESTORE_RETRY);
            result = Ok(SetOutcome::Held);
        }
        match &result {
            Ok(SetOutcome::Applied) => {
                self.eq_pending = false;
                self.eq_written();
            }
            Ok(SetOutcome::Held) => {
                self.eq_pending = true;
                self.eq_pressed.set(None); // older than this change
            }
            Err(_) => {}
        }
        result
    }

    /// Forget button presses from before an EQ write; the write replaced them.
    fn eq_written(&mut self) {
        self.eq_pressed.set(None);
        self.eq_detour = None;
    }

    /// Adopt a preset picked with the button on the headset, so it is what gets restored.
    fn follow_eq_button(&mut self) {
        let Some(preset) = self.eq_pressed.take() else {
            return;
        };
        if self.eq_detour == Some(preset) {
            debug!(preset, "ignoring the echo of an interrupted EQ refresh");
            return;
        }
        self.eq_pending = false;
        self.eq_detour = None;
        self.state_tx.send_modify(|s| s.eq_preset = preset);
        if self.config.eq_preset != preset {
            info!(preset, "EQ preset changed on the headset");
            self.config.eq_preset = preset;
            self.config_tx.send_modify(|c| c.eq_preset = preset);
        }
    }

    /// Switch to another preset and back, once per headset power-on. If the link drops in
    /// between, the restore after it only puts the user's preset back.
    fn refresh_eq(&mut self) {
        self.refresh_due = false;
        if !self.config_tx.borrow().eq_refresh {
            info!("EQ refresh at power-on is turned off");
            return;
        }
        if let Some(Ok(device::PID_V2_HS)) = self.dev.as_ref().map(|d| d.product_id()) {
            info!("no EQ refresh: only the V3 Pro is known to need it");
            return;
        }
        let preset = self.config.eq_preset;
        let other = if preset == 0 { 1 } else { 0 };
        info!(preset, other, "refreshing EQ: other preset, then back");

        let touched = Cell::new(false);
        self.eq_detour = Some(other);
        let sent = self.restore_one("eq (refresh)", |d| set_eq_preset(d, other, &touched));
        if !touched.get() {
            // Nothing changed on the headset: it has no EQ, or the link dropped just now.
            self.eq_detour = None;
            self.refresh_due = self.link != Link::Stable;
            return;
        }
        self.eq_pending = true;
        if sent {
            std::thread::sleep(EQ_REFRESH_PAUSE);
            let _ = self.poll_battery();
        }
        if self.restore_one("eq", |d| set_eq_preset(d, preset, &Cell::new(false))) {
            self.eq_pending = false;
            self.eq_written();
            self.state_tx.send_modify(|s| s.eq_preset = preset);
            info!(preset, "EQ refreshed");
        } else if self.link == Link::Stable {
            self.schedule_restore(RESTORE_RETRY);
        } else {
            warn!(
                preset,
                "link lost during the EQ refresh; the preset is sent again once it is stable"
            );
        }
    }

    /// Restore the config after `delay`, with a fresh set of attempts.
    fn schedule_restore(&mut self, delay: Duration) {
        self.restore_left = RESTORE_ATTEMPTS;
        self.restore_at = Some(self.now + delay);
    }

    /// Apply all config values to the device, verify them and schedule a retry if they
    /// did not take. Best effort: a rejected command doesn't block the rest, but a lost
    /// link ends it, and the next stable link starts over.
    fn restore(&mut self) {
        self.restore_at = None;
        let c = self.config.clone();
        let send_eq = c.eq_preset > 0 || self.eq_pending;
        info!(
            sidetone = c.sidetone,
            eq = send_eq.then_some(c.eq_preset),
            anc = c.anc_enabled,
            power_savings = c.power_savings_minutes,
            "restoring config to device"
        );

        self.restore_one("sidetone", |d| set_sidetone(d, c.sidetone));
        if send_eq {
            // The preset can't be read back, so all of it has to be acknowledged.
            let sent = self.restore_one("eq", |d| set_eq_preset(d, c.eq_preset, &Cell::new(false)));
            self.eq_pending = !sent;
            if sent {
                self.eq_written();
                self.state_tx.send_modify(|s| s.eq_preset = c.eq_preset);
            }
        }
        self.restore_one("anc", |d| set_anc(d, c.anc_enabled, c.anc_level));
        self.restore_one("power_savings", |d| {
            set_power_savings(d, c.power_savings_minutes)
        });
        self.unverified.clear();
        let matched = self.sync_from_device(&["sidetone", "anc", "power_savings"]);

        if self.link != Link::Stable {
            warn!("link lost during the restore; starting over once it is stable");
        } else if matched && !self.eq_pending {
            info!("config restored to the headset");
            if self.refresh_due {
                self.refresh_eq();
            }
        } else if self.restore_left > 1 {
            self.restore_left -= 1;
            self.restore_at = Some(self.now + RESTORE_RETRY);
            warn!(
                attempts_left = self.restore_left,
                "config did not take on the headset; retrying"
            );
        } else {
            self.refresh_due = false;
            warn!(
                "could not confirm the config on the device after {RESTORE_ATTEMPTS} attempts; \
                 giving up until the next reconnect or change"
            );
        }
    }

    /// One step of a restore; skipped once the link is lost.
    fn restore_one(&mut self, name: &str, write: impl FnOnce(&dyn HidIo) -> Result<()>) -> bool {
        self.link == Link::Stable
            && self
                .exchange(write)
                .inspect_err(|e| warn!("restore {name} failed: {e:#}"))
                .is_ok()
    }

    /// One read of `sync_from_device`; skipped once the link is lost.
    fn read_back<T>(
        &mut self,
        name: &str,
        read: impl FnOnce(&dyn HidIo) -> Result<T>,
    ) -> Option<T> {
        if self.link != Link::Stable {
            return None;
        }
        self.exchange(read)
            .inspect_err(|e| warn!("{name} read failed: {e:#}"))
            .ok()
    }

    /// Read sidetone, ANC and auto power-off back from the headset and publish them,
    /// so D-Bus/`status` show what the device actually has rather than what we sent.
    /// Warns when one of the `check`ed values differs from the config. Returns `false` then,
    /// or when nothing could be read, so the caller can retry a restore that did not take.
    fn sync_from_device(&mut self, check: &[&str]) -> bool {
        let sidetone = self.read_back("sidetone", query_sidetone);
        let anc = self.read_back("anc", query_anc);
        let power_off = self.read_back("auto power-off", query_power_savings);
        debug!(?sidetone, ?anc, ?power_off, "read back device state");

        let expected = &self.config;
        // Reading nothing back verifies nothing. A single unreadable value is fine:
        // some headsets lack a feature (e.g. no ANC on the V2 X HyperSpeed).
        let mut matched = sidetone.is_some() || anc.is_some() || power_off.is_some();
        if check.contains(&"sidetone") && sidetone.is_some_and(|v| v != expected.sidetone) {
            warn!(device = ?sidetone, config = expected.sidetone, "sidetone on device differs from config");
            matched = false;
        }
        if check.contains(&"anc")
            && anc.is_some_and(|(on, lvl)| {
                on != expected.anc_enabled || (on && lvl != expected.anc_level)
            })
        {
            warn!(device = ?anc, config_enabled = expected.anc_enabled, config_level = expected.anc_level,
                  "ANC on device differs from config");
            matched = false;
        }
        if check.contains(&"power_savings")
            && power_off.is_some_and(|v| v != expected.power_savings_minutes)
        {
            warn!(device = ?power_off, config = expected.power_savings_minutes,
                  "auto power-off on device differs from config");
            matched = false;
        }

        self.state_tx.send_modify(|s| {
            if let Some(v) = sidetone {
                s.sidetone = v;
            }
            if let Some((on, lvl)) = anc {
                s.anc_enabled = on;
                s.anc_level = lvl;
            }
            if let Some(v) = power_off {
                s.power_savings_minutes = v;
            }
        });
        matched
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Ask the dongle itself (not the headset) for its edition ID and log the outcome.
///
/// Read-only; Synapse sends the same command routinely. The point is the log line:
/// if the dongle answers, the headset is off/unpaired; if even the dongle is silent,
/// it is in the stuck state that only a physical replug has been seen to clear.
fn log_dongle_probe(dev: &dyn HidIo, attempt: u32) {
    let report = Report::new_with_flags(
        0x60,
        cmd::FLAGS_DONGLE,
        cmd::EDITION_CLASS,
        cmd::EDITION_ID,
        &[0x00, 0x00],
    );
    match device::send(dev, &report) {
        Ok(r) => info!(
            attempt,
            edition = r.args().first().copied().unwrap_or(0),
            "dongle responds, headset does not (headset off, out of range, or not paired to this dongle)"
        ),
        Err(e) if is_link_down(&e) => {
            if let Some(id) = dongle_missing_usb_quirk() {
                if usbcore_quirks_set(id) {
                    warn!(
                        attempt,
                        "dongle itself is not responding; usbcore.quirks={id}:r is set but not \
                         in effect. Kernels with this fix built in treat the setting as a toggle, \
                         so there it turns the fix off: remove it and replug the dongle. \
                         On an older kernel, replug the dongle or update the kernel \
                         (see Troubleshooting in the README)"
                    )
                } else {
                    warn!(
                        attempt,
                        "dongle itself is not responding; {id} was enumerated without the USB \
                         config-descriptor quirk it needs: update your kernel, or set \
                         usbcore.quirks={id}:r until your kernel has it built in, and replug \
                         the dongle (see Troubleshooting in the README)"
                    )
                }
            } else {
                warn!(
                    attempt,
                    "dongle itself is not responding; unplug the dongle for ~10s and plug it back in \
                     (a reboot is not enough, USB power stays on)"
                )
            }
        }
        Err(e) => warn!(attempt, "dongle probe failed: {e:#}"),
    }
}

/// True when the error means the dongle is alive but the headset is not linked,
/// as opposed to an I/O failure on the hidraw handle.
fn is_link_down(e: &anyhow::Error) -> bool {
    e.downcast_ref::<device::NoResponse>().is_some()
}

/// `USB_QUIRK_WINDOWS_CONFIG_REQ_SIZE` (quirk letter `r`) in the kernel's
/// `include/linux/usb/quirks.h`.
const USB_QUIRK_WINDOWS_CONFIG_REQ_SIZE: u32 = 1 << 19;

/// The USB ID of a plugged-in V3 Pro dongle that was enumerated without the
/// 255-byte config-descriptor read, if there is one.
///
/// Without it these dongles can ignore every command on interface 5, even their own
/// edition query, while audio keeps working. A replug alone does not help, so the
/// log should point at the quirk. The device's own `quirks` attribute covers both
/// ways of getting it: the kernel's built-in table and `usbcore.quirks`.
fn dongle_missing_usb_quirk() -> Option<&'static str> {
    let entries = std::fs::read_dir("/sys/bus/usb/devices").ok()?;
    entries.flatten().find_map(|entry| {
        let read = |name: &str| std::fs::read_to_string(entry.path().join(name)).ok();
        let id = match (read("idVendor")?.trim(), read("idProduct")?.trim()) {
            ("1532", "0577") => "1532:0577",
            ("1532", "0a55") => "1532:0a55",
            _ => return None,
        };
        lacks_config_req_quirk(&read("quirks")?).then_some(id)
    })
}

/// Whether a sysfs `quirks` value (e.g. `0x80000`) lacks the quirk. Unparsable
/// values count as "not lacking" so we never give advice we can't back up.
fn lacks_config_req_quirk(attr: &str) -> bool {
    u32::from_str_radix(attr.trim().trim_start_matches("0x"), 16)
        .is_ok_and(|bits| bits & USB_QUIRK_WINDOWS_CONFIG_REQ_SIZE == 0)
}

/// Pause before checking a silent dongle again, after `misses` failed checks in a row:
/// 5, 10, 20, 40, then 60 s. Kept just under the tick so a check is not skipped.
fn silent_backoff(misses: u32) -> Duration {
    let secs = 5u64 << misses.saturating_sub(1).min(4);
    Duration::from_secs(secs).min(SILENT_BACKOFF_MAX) - Duration::from_millis(500)
}

/// The dongle answered the battery query itself: no headset is linked to it.
#[derive(Debug)]
struct NoHeadsetLinked;

impl std::fmt::Display for NoHeadsetLinked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "dongle reports no headset linked (battery=0xff)")
    }
}

/// Whether the user set the quirk for `id` ("1532:0577") through `usbcore.quirks`.
///
/// The kernel XORs that setting with its built-in table, so if it is set and the device
/// still lacks the quirk, the setting is most likely what turned the built-in one off.
fn usbcore_quirks_set(id: &str) -> bool {
    std::fs::read_to_string("/sys/module/usbcore/parameters/quirks")
        .is_ok_and(|param| lists_config_req_quirk(&param, id))
}

/// Whether a `usbcore.quirks` value (`vid:pid:letters,...`) has the letter `r` for `id`.
fn lists_config_req_quirk(param: &str, id: &str) -> bool {
    let hex = |s: &str| u16::from_str_radix(s.trim(), 16).ok();
    let Some((vid, pid)) = id.split_once(':') else {
        return false;
    };
    param.split(',').any(|entry| {
        let mut fields = entry.trim().splitn(3, ':');
        let mut next = || fields.next().unwrap_or_default();
        hex(next()) == hex(vid) && hex(next()) == hex(pid) && next().contains('r')
    })
}

/// True when the hidraw handle itself failed (dongle unplugged) and must be reopened.
fn is_io_error(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<hidapi::HidError>())
}

// ---------------------------------------------------------------------------
// HID operations
// ---------------------------------------------------------------------------

fn set_sidetone(dev: &dyn HidIo, level: u8) -> Result<()> {
    // "Set Sidetone status" = on; Synapse sends this before setting the volume.
    let enable = Report::new(
        0x60,
        cmd::SIDETONE_ENABLE_CLASS,
        cmd::SIDETONE_ID,
        &[0x01, 0x00],
    );
    device::send(dev, &enable)?;
    let set = Report::new(
        0x60,
        cmd::SIDETONE_SET_CLASS,
        cmd::SIDETONE_ID,
        &[level, 0x00],
    );
    device::send(dev, &set)?;
    Ok(())
}

fn query_battery(dev: &dyn HidIo) -> Result<BatteryState> {
    let report = Report::new(0x60, cmd::BATTERY_CLASS, cmd::BATTERY_ID, &[0x00]);
    let response = device::send(dev, &report)?;
    let args = response.args();
    anyhow::ensure!(args.len() >= 2, "battery response too short");
    // 0xff is the dongle's "no headset linked" sentinel (headset off or out of range).
    // Still a link-down (NoResponse downcasts through the context), but worded
    // differently from true silence so logs can tell the two apart.
    if args[0] == 0xff {
        return Err(anyhow::Error::new(device::NoResponse).context(NoHeadsetLinked));
    }
    anyhow::ensure!(
        args[0] <= 100,
        "battery percentage out of range: {}",
        args[0]
    );
    Ok(BatteryState {
        percentage: args[0],
        charging: args[1] != 0x00,
    })
}

fn set_anc(dev: &dyn HidIo, enabled: bool, level: u8) -> Result<()> {
    let level = level.clamp(cmd::ANC_LEVEL_MIN, cmd::ANC_LEVEL_MAX);
    let report = Report::new(
        0x60,
        cmd::ANC_CLASS,
        cmd::ANC_ID,
        &[enabled as u8, level, 0x00],
    );
    device::send(dev, &report)?;
    Ok(())
}

fn set_power_savings(dev: &dyn HidIo, minutes: u8) -> Result<()> {
    let report = Report::new(
        0x60,
        cmd::POWER_SAVINGS_CLASS,
        cmd::POWER_SAVINGS_ID,
        &[minutes, 0x00],
    );
    device::send(dev, &report)?;
    Ok(())
}

/// Meta args per preset (7 bytes): index, voice prompt, in button cycle, active, library id.
/// The headset acknowledges a preset sent with active=0, but stays on the current one.
const EQ_META: [[u8; 7]; 5] = [
    [0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00],
    [0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00],
    [0x02, 0x03, 0x01, 0x01, 0x03, 0x00, 0x00],
    [0x03, 0x02, 0x01, 0x01, 0x02, 0x00, 0x00],
    [0x04, 0x04, 0x01, 0x01, 0x0b, 0x00, 0x00],
];

/// Select a preset stored on the headset. Its curve is left as it is there.
///
/// `touched` is set once the headset may hold part of the sequence. If it then fails,
/// the whole sequence must be sent again; it cannot be resumed from the middle.
fn set_eq_preset(dev: &dyn HidIo, preset: u8, touched: &Cell<bool>) -> Result<()> {
    anyhow::ensure!(
        preset < cmd::EQ_PRESET_COUNT,
        "preset index out of range (0–8)"
    );

    // Only presets 0–4 have captured data; 5–8 use that of preset 0 with their index.
    let mut meta = *EQ_META.get(preset as usize).unwrap_or(&EQ_META[0]);
    meta[0] = preset;

    // 1. BEGIN
    device::send(
        dev,
        &Report::new(0x60, cmd::EQ_STATE_CLASS, cmd::EQ_STATE_ID, &[0x01, 0x00]),
    )?;

    // 2. SET meta
    touched.set(true);
    device::send(
        dev,
        &Report::new(0x60, cmd::EQ_META_CLASS, cmd::EQ_META_ID, &meta),
    )?;

    // 3. APPLY
    device::send(
        dev,
        &Report::new(0x60, cmd::EQ_STATE_CLASS, cmd::EQ_STATE_ID, &[0x02, 0x00]),
    )?;

    Ok(())
}

fn query_anc(dev: &dyn HidIo) -> Result<(bool, u8)> {
    let report = Report::new(0x60, cmd::ANC_GET_CLASS, cmd::ANC_ID, &[0x00, 0x00, 0x00]);
    let response = device::send(dev, &report)?;
    let args = response.args();
    anyhow::ensure!(args.len() >= 2, "anc response too short");
    anyhow::ensure!(args[0] <= 1, "anc enabled flag out of range: {}", args[0]);
    anyhow::ensure!(
        (cmd::ANC_LEVEL_MIN..=cmd::ANC_LEVEL_MAX).contains(&args[1]),
        "anc level out of range: {}",
        args[1]
    );
    Ok((args[0] == 1, args[1]))
}

fn query_power_savings(dev: &dyn HidIo) -> Result<u8> {
    let report = Report::new(
        0x60,
        cmd::POWER_SAVINGS_GET_CLASS,
        cmd::POWER_SAVINGS_ID,
        &[0x00, 0x00],
    );
    let response = device::send(dev, &report)?;
    let args = response.args();
    anyhow::ensure!(!args.is_empty(), "auto power-off response empty");
    Ok(args[0])
}

/// Firmware as "1.4.4", or "1.4.4 / 1.3.3" when the two reported components differ.
fn query_firmware(dev: &dyn HidIo) -> Result<String> {
    let report = Report::new(0x60, cmd::FIRMWARE_CLASS, cmd::FIRMWARE_ID, &[0x00; 9]);
    let response = device::send(dev, &report)?;
    let args = response.args();
    anyhow::ensure!(args.len() >= 8, "firmware response too short");
    let fmt = |v: &[u8]| {
        if v[3] == 0 {
            format!("{}.{}.{}", v[0], v[1], v[2])
        } else {
            format!("{}.{}.{}.{}", v[0], v[1], v[2], v[3])
        }
    };
    let (a, b) = (fmt(&args[0..4]), fmt(&args[4..8]));
    Ok(if a == b { a } else { format!("{a} / {b}") })
}

fn query_sidetone(dev: &dyn HidIo) -> Result<u8> {
    let report = Report::new(
        0x60,
        cmd::SIDETONE_GET_CLASS,
        cmd::SIDETONE_ID,
        &[0x00, 0x00],
    );
    let response = device::send(dev, &report)?;
    let args = response.args();
    anyhow::ensure!(!args.is_empty(), "sidetone response empty");
    anyhow::ensure!(
        args[0] <= cmd::SIDETONE_MAX,
        "sidetone out of range: {}",
        args[0]
    );
    Ok(args[0])
}

#[cfg(test)]
mod sim_tests;

#[cfg(test)]
mod tests {
    use super::{lacks_config_req_quirk, lists_config_req_quirk};

    #[test]
    fn detects_missing_config_req_quirk() {
        assert!(lacks_config_req_quirk("0x0\n"));
        assert!(lacks_config_req_quirk("0x400\n"));
        assert!(!lacks_config_req_quirk("0x80000\n"));
        assert!(!lacks_config_req_quirk("0x80400\n"));
        assert!(!lacks_config_req_quirk(""));
    }

    #[test]
    fn finds_quirk_in_usbcore_setting() {
        let id = "1532:0577";
        assert!(lists_config_req_quirk("1532:0577:r\n", id));
        assert!(lists_config_req_quirk("046d:c08b:k,1532:577:gr\n", id));
        assert!(!lists_config_req_quirk("1532:0a55:r", id));
        assert!(!lists_config_req_quirk("1532:0577:k", id));
        assert!(!lists_config_req_quirk("(null)\n", id));
        assert!(!lists_config_req_quirk("", id));
    }
}

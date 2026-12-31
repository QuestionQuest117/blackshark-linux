//! Drives the actor against a simulated dongle + headset, with made-up time.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use hidapi::{HidError, HidResult};

use super::*;

const TICK: Duration = Duration::from_secs(5);

/// Every (class, id) the daemon may send. Anything else fails the test.
const ALLOWED: [(u8, u8); 14] = [
    (cmd::BATTERY_CLASS, cmd::BATTERY_ID),
    (cmd::FIRMWARE_CLASS, cmd::FIRMWARE_ID),
    (cmd::EDITION_CLASS, cmd::EDITION_ID),
    (cmd::SIDETONE_ENABLE_CLASS, cmd::SIDETONE_ID),
    (cmd::SIDETONE_SET_CLASS, cmd::SIDETONE_ID),
    (cmd::SIDETONE_GET_CLASS, cmd::SIDETONE_ID),
    (cmd::EQ_STATE_CLASS, cmd::EQ_STATE_ID),
    (cmd::EQ_BANDS_CLASS, cmd::EQ_BANDS_ID),
    (cmd::EQ_META_CLASS, cmd::EQ_META_ID),
    (cmd::EQ_COMMIT_CLASS, cmd::EQ_COMMIT_ID),
    (cmd::ANC_CLASS, cmd::ANC_ID),
    (cmd::ANC_GET_CLASS, cmd::ANC_ID),
    (cmd::POWER_SAVINGS_CLASS, cmd::POWER_SAVINGS_ID),
    (cmd::POWER_SAVINGS_GET_CLASS, cmd::POWER_SAVINGS_ID),
];

/// Commands that change something on the headset (everything but reads).
const WRITES: [u8; 8] = [
    cmd::SIDETONE_ENABLE_CLASS,
    cmd::SIDETONE_SET_CLASS,
    cmd::EQ_STATE_CLASS,
    cmd::EQ_BANDS_CLASS,
    cmd::EQ_META_CLASS,
    cmd::EQ_COMMIT_CLASS,
    cmd::ANC_CLASS,
    cmd::POWER_SAVINGS_CLASS,
];

struct Sim {
    plugged: bool,
    linked: bool,
    /// What an unlinked dongle does with a battery query: answer 0xff or stay silent.
    reports_unlinked: bool,
    /// Lose the link when a command of this class arrives (it is not answered)...
    drop_on: Option<u8>,
    /// ...and have it back in time for the next command.
    blink: bool,
    /// Acknowledge writes without keeping them.
    ignore_writes: bool,
    /// Never answer this class, as if the headset lacked the feature.
    unsupported: Option<u8>,
    sidetone: u8,
    anc: [u8; 2],
    power_savings: u8,
    /// Preset whose five commands all arrived, and how far the current sequence got.
    eq: Option<u8>,
    eq_steps: Vec<u8>,
    replies: VecDeque<[u8; 64]>,
    /// Classes of all commands received since the last `take_log`.
    log: Vec<u8>,
}

impl Sim {
    fn command(&mut self, r: &[u8]) {
        let (flags, class, id, args) = (r[9], r[10], r[12], &r[13..]);
        assert!(
            ALLOWED.contains(&(class, id)),
            "unknown command {class:#x}/{id:#x}"
        );
        self.log.push(class);

        if flags == cmd::FLAGS_DONGLE {
            return self.reply(class, &[1]);
        }
        if self.drop_on == Some(class) {
            self.drop_on = None;
            self.linked = self.blink;
            self.eq_steps.clear();
            return;
        }
        if !self.linked {
            if self.reports_unlinked && class == cmd::BATTERY_CLASS {
                self.reply(class, &[0xff, 0]);
            }
            return;
        }
        if self.unsupported == Some(class) {
            return;
        }
        let keep = !self.ignore_writes;
        match class {
            cmd::BATTERY_CLASS => return self.reply(class, &[80, 0]),
            cmd::FIRMWARE_CLASS => return self.reply(class, &[1, 4, 4, 0, 1, 4, 4, 0]),
            cmd::SIDETONE_GET_CLASS => return self.reply(class, &[self.sidetone]),
            cmd::ANC_GET_CLASS => return self.reply(class, &self.anc.clone()),
            cmd::POWER_SAVINGS_GET_CLASS => return self.reply(class, &[self.power_savings]),
            cmd::SIDETONE_SET_CLASS if keep => self.sidetone = args[0],
            cmd::ANC_CLASS if keep => self.anc = [args[0], args[1]],
            cmd::POWER_SAVINGS_CLASS if keep => self.power_savings = args[0],
            cmd::EQ_STATE_CLASS if args[0] == 1 => self.eq_steps = vec![class],
            cmd::EQ_STATE_CLASS | cmd::EQ_BANDS_CLASS | cmd::EQ_META_CLASS => {
                self.eq_steps.push(class)
            }
            cmd::EQ_COMMIT_CLASS => {
                let full = [0xe1, 0x95, 0xe0, 0xe1];
                self.eq = (self.eq_steps == full).then_some(args[0]);
            }
            _ => {}
        }
        self.reply(class, &[]);
    }

    fn reply(&mut self, class: u8, args: &[u8]) {
        let mut r = [0u8; 64];
        r[0] = 0x02;
        r[1] = 0x02; // ok
        r[6] = 3 + args.len() as u8;
        r[10] = class;
        r[11] = 0x01;
        r[13..13 + args.len()].copy_from_slice(args);
        self.replies.push_back(r);
    }
}

struct SimIo(Rc<RefCell<Sim>>);

fn unplugged() -> HidError {
    HidError::HidApiError {
        message: "No such device".into(),
    }
}

impl HidIo for SimIo {
    fn write(&self, data: &[u8]) -> HidResult<usize> {
        let mut sim = self.0.borrow_mut();
        if !sim.plugged {
            return Err(unplugged());
        }
        sim.command(data);
        Ok(data.len())
    }

    // An empty queue counts as an instant timeout, so tests don't wait.
    fn read_timeout(&self, buf: &mut [u8], _timeout: i32) -> HidResult<usize> {
        let mut sim = self.0.borrow_mut();
        if !sim.plugged {
            return Err(unplugged());
        }
        Ok(sim.replies.pop_front().map_or(0, |r| {
            buf.copy_from_slice(&r);
            r.len()
        }))
    }
}

struct Bench {
    sim: Rc<RefCell<Sim>>,
    actor: Actor,
    state: watch::Receiver<SharedState>,
    now: Instant,
}

impl Bench {
    fn new(config: Config) -> Self {
        let sim = Rc::new(RefCell::new(Sim {
            plugged: true,
            linked: true,
            reports_unlinked: false,
            drop_on: None,
            blink: false,
            ignore_writes: false,
            unsupported: None,
            sidetone: 0,
            anc: [0, 1],
            power_savings: 0,
            eq: None,
            eq_steps: vec![],
            replies: VecDeque::new(),
            log: vec![],
        }));
        let (state_tx, state) = watch::channel(SharedState::default());
        let handle = sim.clone();
        let open: OpenFn = Box::new(move || {
            anyhow::ensure!(handle.borrow().plugged, "not plugged in");
            Ok(Box::new(SimIo(handle.clone())))
        });
        let actor = Actor::new(open, state_tx, config);
        Self {
            sim,
            actor,
            state,
            now: Instant::now(),
        }
    }

    /// A bench whose link is stable and whose config has been restored.
    fn stable(config: Config) -> Self {
        let mut b = Self::new(config);
        b.ticks(4);
        assert_eq!(b.actor.link, Link::Stable);
        assert_eq!(b.actor.restore_at, None);
        b.take_log();
        b
    }

    fn ticks(&mut self, n: u32) {
        for _ in 0..n {
            self.now += TICK;
            self.actor.handle(HidCommand::Tick, self.now);
        }
    }

    fn set(
        &mut self,
        cmd: impl FnOnce(oneshot::Sender<Result<SetOutcome>>) -> HidCommand,
    ) -> Result<SetOutcome> {
        let (tx, mut rx) = oneshot::channel();
        self.actor.handle(cmd(tx), self.now);
        rx.try_recv().unwrap()
    }

    fn set_eq(&mut self, preset: u8) -> Result<SetOutcome> {
        self.set(|reply| HidCommand::SetEq { preset, reply })
    }

    fn set_sidetone(&mut self, level: u8) -> Result<SetOutcome> {
        self.set(|reply| HidCommand::SetSidetone { level, reply })
    }

    fn sim(&self) -> std::cell::RefMut<'_, Sim> {
        self.sim.borrow_mut()
    }

    fn take_log(&self) -> Vec<u8> {
        std::mem::take(&mut self.sim().log)
    }

    /// Classes of the commands since the last look that change something.
    fn take_writes(&self) -> Vec<u8> {
        let mut log = self.take_log();
        log.retain(|c| WRITES.contains(c));
        log
    }

    fn connected(&self) -> bool {
        self.state.borrow().connected
    }
}

fn config() -> Config {
    Config {
        sidetone: 5,
        eq_preset: 2,
        anc_enabled: true,
        anc_level: 4,
        power_savings_minutes: 30,
    }
}

fn assert_restored(b: &Bench) {
    let sim = b.sim();
    assert_eq!(sim.sidetone, 5);
    assert_eq!(sim.eq, Some(2));
    assert_eq!(sim.anc, [1, 4]);
    assert_eq!(sim.power_savings, 30);
}

#[test]
fn restores_only_after_the_link_settled() {
    let mut b = Bench::new(config());
    b.ticks(2); // answering for 5 s
    assert!(b.connected());
    assert_eq!(b.take_writes(), [], "wrote before the link settled");
    b.ticks(1);
    assert_restored(&b);
    assert_eq!(b.state.borrow().eq_preset, 2);
}

#[test]
fn settling_starts_over_when_the_link_drops_again() {
    let mut b = Bench::new(config());
    b.ticks(2);
    b.sim().linked = false;
    b.ticks(1);
    assert!(!b.connected());
    b.sim().linked = true;
    b.ticks(2);
    assert!(b.connected());
    assert_eq!(b.take_writes(), [], "counted time from before the drop");
    b.ticks(1);
    assert_restored(&b);
}

#[test]
fn dropout_in_the_middle_of_an_eq_write() {
    // Lose the link on each step of the sequence after the first.
    for step in [
        cmd::EQ_BANDS_CLASS,
        cmd::EQ_META_CLASS,
        cmd::EQ_COMMIT_CLASS,
    ] {
        let mut b = Bench::stable(config());
        b.sim().drop_on = Some(step);
        assert_eq!(b.set_eq(3).unwrap(), SetOutcome::Held);
        assert!(!b.connected());
        assert_eq!(b.take_writes().last(), Some(&step), "wrote after the drop");

        b.ticks(60);
        assert_eq!(b.take_writes(), [], "wrote during the dropout");

        b.sim().linked = true;
        b.ticks(15 + 3);
        assert_eq!(b.sim().eq, Some(3), "whole sequence sent again");
        assert_eq!(b.state.borrow().eq_preset, 3);
    }
}

#[test]
fn dropout_in_the_middle_of_a_restore() {
    for step in WRITES {
        let mut b = Bench::new(config());
        b.sim().drop_on = Some(step);
        b.ticks(3);
        assert!(!b.connected());
        assert_eq!(b.take_writes().last(), Some(&step), "wrote after the drop");
        b.ticks(60);
        assert_eq!(b.take_writes(), []);
        b.sim().linked = true;
        b.ticks(15 + 3);
        assert_restored(&b);
    }
}

#[test]
fn half_written_eq_is_resent_when_the_link_only_blinked() {
    let mut b = Bench::stable(Config::default());
    b.sim().drop_on = Some(cmd::EQ_META_CLASS);
    b.sim().blink = true;
    assert_eq!(b.set_eq(1).unwrap(), SetOutcome::Held);
    assert!(b.connected());
    b.ticks(1);
    assert_eq!(b.sim().eq, Some(1));
}

#[test]
fn held_flat_preset_is_sent() {
    // Preset 0 is normally left alone by a restore, but not when the user asked for it.
    let mut b = Bench::stable(config());
    b.sim().linked = false;
    assert_eq!(b.set_eq(0).unwrap(), SetOutcome::Held);
    b.sim().linked = true;
    b.ticks(4);
    assert_eq!(b.sim().eq, Some(0));
}

#[test]
fn changes_during_a_dropout_are_held_and_the_latest_wins() {
    let mut b = Bench::stable(config());
    b.sim().linked = false;
    // The daemon has not noticed yet; the check before the write does.
    assert!(b.connected());
    assert_eq!(b.set_sidetone(9).unwrap(), SetOutcome::Held);
    assert!(!b.connected());
    assert_eq!(b.set_sidetone(11).unwrap(), SetOutcome::Held);
    b.actor.handle(HidCommand::VerifyConfig, b.now);
    assert_eq!(b.take_writes(), []);
    b.sim().linked = true;
    b.ticks(4);
    assert_eq!(b.sim().sidetone, 11);
    assert_eq!(b.state.borrow().sidetone, 11);
}

#[test]
fn a_change_is_written_once_and_survives_a_reconnect() {
    let mut b = Bench::stable(config());
    assert_eq!(b.set_sidetone(9).unwrap(), SetOutcome::Applied);
    b.actor.handle(HidCommand::VerifyConfig, b.now);
    assert_eq!(
        b.take_writes(),
        [cmd::SIDETONE_ENABLE_CLASS, cmd::SIDETONE_SET_CLASS]
    );
    b.sim().linked = false;
    b.ticks(7);
    b.sim().linked = true;
    b.sim().sidetone = 0;
    b.ticks(15 + 3);
    assert_eq!(b.sim().sidetone, 9);
}

#[test]
fn restore_retries_are_limited() {
    let mut b = Bench::new(config());
    b.sim().ignore_writes = true;
    b.ticks(100);
    assert!(b.connected());
    let restores = b
        .take_writes()
        .iter()
        .filter(|c| **c == cmd::ANC_CLASS)
        .count();
    assert_eq!(restores, RESTORE_ATTEMPTS as usize);
}

#[test]
fn stale_connected_state_is_bounded() {
    let mut b = Bench::stable(config());
    b.sim().linked = false;
    b.ticks((LINK_CHECK_INTERVAL.as_secs() / TICK.as_secs()) as u32 + 1);
    assert!(!b.connected());
}

#[test]
fn silent_dongle_is_checked_less_and_less_often() {
    let mut b = Bench::new(config());
    b.sim().linked = false;
    b.ticks(12 * 10); // 10 minutes
    let checks = |log: Vec<u8>| log.iter().filter(|c| **c == cmd::BATTERY_CLASS).count();
    let n = checks(b.take_log());
    assert!((10..=16).contains(&n), "{n} checks in 10 minutes");

    // A dongle that says "no headset" costs nothing to ask, so a power-on is seen at once.
    b.sim().reports_unlinked = true;
    b.ticks(12);
    b.take_log();
    b.ticks(12);
    assert_eq!(checks(b.take_log()), 12);
    b.sim().linked = true;
    b.ticks(1);
    assert!(b.connected());
}

#[test]
fn queued_report_ends_the_backoff() {
    let mut b = Bench::new(config());
    b.sim().linked = false;
    b.ticks(12 * 5);
    b.sim().linked = true;
    b.sim().reply(0x2a, &[1]); // unsolicited push
    b.ticks(1);
    assert!(b.connected());
}

#[test]
fn unplugged_dongle_is_noticed_and_reopened() {
    let mut b = Bench::stable(config());
    b.sim().plugged = false;
    b.ticks(1);
    assert!(!b.connected());
    assert!(b.actor.dev.is_none());
    b.ticks(20);
    b.sim().plugged = true;
    b.sim().sidetone = 0;
    b.ticks(3);
    assert_restored(&b);
}

#[test]
fn ignored_command_is_not_taken_for_a_dropout() {
    // The V2 X HyperSpeed never answers EQ commands.
    let mut b = Bench::stable(Config::default());
    b.sim().unsupported = Some(cmd::EQ_STATE_CLASS);
    assert!(b.set_eq(3).is_err());
    assert!(b.connected());
    assert_eq!(b.actor.config.eq_preset, 0);
    b.take_log();
    b.ticks(20);
    assert_eq!(b.take_writes(), []);
}

#[test]
fn a_change_made_on_the_headset_is_not_undone_by_another_setting() {
    let mut b = Bench::stable(config());
    b.sim().anc = [0, 4]; // turned off on the headset
    b.set_sidetone(9).unwrap();
    b.actor.handle(HidCommand::VerifyConfig, b.now);
    b.ticks(3);
    assert_eq!(b.sim().sidetone, 9);
    assert_eq!(b.sim().anc, [0, 4]);
    assert!(!b.state.borrow().anc_enabled, "shown as it is");
}

#[test]
fn a_change_the_headset_did_not_keep_is_sent_again() {
    let mut b = Bench::stable(config());
    b.sim().ignore_writes = true;
    b.set_sidetone(9).unwrap();
    b.actor.handle(HidCommand::VerifyConfig, b.now);
    b.sim().ignore_writes = false;
    b.ticks(1);
    assert_eq!(b.sim().sidetone, 9);
}

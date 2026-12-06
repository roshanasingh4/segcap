//! What happens when the server stops accepting the device token.
//!
//! A token is refused when the device was removed on the server, when the
//! server's database was restored from before the enrollment, or when the
//! token store on this PC holds a token of another installation. None of
//! that gets better by asking again, and a recorder that runs for hours
//! would otherwise ask thousands of times: every sealed segment, every
//! heartbeat, every poll.
//!
//! [`AuthWatch`] sits at the one place every request made with the device
//! token passes through ([`crate::ApiClient`]). After a `401` it lets
//! nothing out except a single probe now and then (after a minute, then
//! two, four, up to fifteen), and every other request is answered locally
//! as refused, without touching the network. One accepted probe ends the
//! lockout.
//!
//! One `401` alone does not make the app ask the user to enroll again: a
//! server that is being restored or a proxy in the way can answer one by
//! mistake. The first probe goes out a few seconds after the first
//! refusal ([`DEFAULT_CONFIRM_DELAY`]), and only once a probe has been
//! refused too is the refusal confirmed ([`AuthWatch::confirmed`]): that is
//! what the status reports, and what "Enroll again" waits for.
//!
//! Nothing in the journal changes meanwhile: the backlog waits, and goes
//! up when the token works again or the device is enrolled again (a new
//! uploader with a new token starts with a clean watch).
//!
//! A `403` is something else for most routes: the token is fine, but the
//! session belongs to another device. That parks the session and nothing
//! more. Only on a route that is about the device itself (the heartbeat)
//! does a `403` mean the device is refused, and it is treated like a
//! `401`.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Wait before the first probe; doubles with every probe that is refused.
pub const DEFAULT_PROBE_DELAY: Duration = Duration::from_secs(60);
/// The longest wait between two probes.
pub const MAX_PROBE_DELAY: Duration = Duration::from_secs(15 * 60);
/// Wait before the probe that confirms a first refusal.
pub const DEFAULT_CONFIRM_DELAY: Duration = Duration::from_secs(5);

/// What may happen to a request that is about to be sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admit {
    /// The token is not known to be refused: send.
    Send,
    /// The token was refused, and it is time to ask once more: send this
    /// one request.
    Probe,
    /// The token was refused: do not send. Carries the server's reason.
    Refuse(String),
}

#[derive(Debug)]
struct Rejected {
    reason: String,
    /// Probes let through so far.
    probes: u32,
    next_probe: Instant,
    /// A probe was refused too: the refusal is not a passing mistake.
    confirmed: bool,
}

#[derive(Debug, Default)]
struct State {
    rejected: Option<Rejected>,
    /// A lockout ended since [`AuthWatch::take_recovered`] was last asked.
    recovered: bool,
}

/// Remembers whether the server accepts the device token.
#[derive(Debug)]
pub struct AuthWatch {
    state: Mutex<State>,
    probe_delay: Duration,
    /// Wait before the first probe; at most `probe_delay`.
    confirm_delay: Duration,
}

impl Default for AuthWatch {
    fn default() -> Self {
        Self::new(DEFAULT_PROBE_DELAY)
    }
}

/// The wait before probe number `probes` (0 for the first).
pub fn probe_delay(base: Duration, probes: u32) -> Duration {
    base.checked_mul(1u32 << probes.min(16))
        .map_or(MAX_PROBE_DELAY, |d| d.min(MAX_PROBE_DELAY.max(base)))
}

impl AuthWatch {
    /// Probes `probe_delay` after a refusal, then doubling.
    pub fn new(probe_delay: Duration) -> Self {
        Self {
            state: Mutex::new(State::default()),
            probe_delay,
            confirm_delay: probe_delay,
        }
    }

    /// The first probe after a refusal goes out after `delay` (at most
    /// the probe delay), to confirm the refusal soon; the ones after it
    /// keep the schedule of [`Self::new`], counted from it.
    pub fn with_confirm_delay(mut self, delay: Duration) -> Self {
        self.confirm_delay = delay.min(self.probe_delay);
        self
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Asked before every request made with the device token.
    pub fn admit(&self, now: Instant) -> Admit {
        let mut state = self.state();
        match state.rejected.as_mut() {
            None => Admit::Send,
            Some(r) if now >= r.next_probe => {
                // The next one is due only after this one had its time,
                // whether or not it is ever answered. An early probe to
                // confirm does not count in the doubling.
                let early = self.confirm_delay < self.probe_delay;
                let index = if early { r.probes } else { r.probes + 1 };
                r.probes += 1;
                r.next_probe = now + probe_delay(self.probe_delay, index);
                Admit::Probe
            }
            Some(r) => Admit::Refuse(r.reason.clone()),
        }
    }

    /// The server accepted a request made with the token.
    pub fn accepted(&self) {
        let mut state = self.state();
        if state.rejected.take().is_some() {
            state.recovered = true;
        }
    }

    /// The server refused the token itself, on a request that was not a
    /// probe (one admitted with [`Admit::Send`]).
    pub fn refused(&self, now: Instant, reason: impl Into<String>) {
        self.refusal(now, reason.into(), false);
    }

    /// The server refused a request admitted as [`Admit::Probe`]: the
    /// refusal is confirmed.
    pub fn probe_refused(&self, now: Instant, reason: impl Into<String>) {
        self.refusal(now, reason.into(), true);
    }

    fn refusal(&self, now: Instant, reason: String, probe: bool) {
        let mut state = self.state();
        match state.rejected.as_mut() {
            // A probe that was refused, or an answer that was under way:
            // the schedule set when the probe was let through stands.
            Some(r) => {
                r.reason = reason;
                r.confirmed |= probe;
            }
            None => {
                state.rejected = Some(Rejected {
                    reason,
                    probes: 0,
                    next_probe: now + self.confirm_delay,
                    // A probe that finds the gate open again (it was
                    // accepted in between) is an ordinary first refusal.
                    confirmed: false,
                })
            }
        }
    }

    /// Why the token is refused, while it is: from the first refusal on,
    /// nothing but probes is sent.
    pub fn rejected(&self) -> Option<String> {
        self.state().rejected.as_ref().map(|r| r.reason.clone())
    }

    /// Why the token is refused, once a probe was refused too: the
    /// device has to be enrolled again.
    pub fn confirmed(&self) -> Option<String> {
        self.state()
            .rejected
            .as_ref()
            .filter(|r| r.confirmed)
            .map(|r| r.reason.clone())
    }

    /// When the next probe may go out, while the token is refused.
    pub fn next_probe(&self) -> Option<Instant> {
        self.state().rejected.as_ref().map(|r| r.next_probe)
    }

    /// Whether a lockout ended since this was last asked.
    pub fn take_recovered(&self) -> bool {
        std::mem::take(&mut self.state().recovered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    #[test]
    fn everything_is_sent_while_the_token_is_accepted() {
        let watch = AuthWatch::default();
        let t0 = Instant::now();
        for i in 0..100 {
            assert_eq!(watch.admit(t0 + S * i), Admit::Send);
        }
        assert_eq!(watch.rejected(), None);
        assert!(!watch.take_recovered());
    }

    #[test]
    fn after_a_refusal_one_probe_goes_out_per_growing_interval() {
        let watch = AuthWatch::new(60 * S);
        let t0 = Instant::now();
        watch.refused(t0, "unauthorized");
        assert_eq!(watch.rejected().as_deref(), Some("unauthorized"));
        // An hour of the uploader asking every second.
        let mut probes = Vec::new();
        for second in 0..3600u32 {
            let now = t0 + S * second;
            match watch.admit(now) {
                Admit::Send => panic!("sent while refused"),
                Admit::Refuse(reason) => assert_eq!(reason, "unauthorized"),
                Admit::Probe => {
                    probes.push(second);
                    // The server still says no.
                    watch.refused(now, "unauthorized");
                }
            }
        }
        // 1, 2, 4, 8 minutes apart, then every 15: six requests in an
        // hour instead of thousands.
        assert_eq!(probes, [60, 180, 420, 900, 1800, 2700]);
    }

    #[test]
    fn a_probe_that_is_never_answered_does_not_open_the_gate() {
        let watch = AuthWatch::new(60 * S);
        let t0 = Instant::now();
        watch.refused(t0, "unauthorized");
        assert_eq!(watch.admit(t0 + 60 * S), Admit::Probe);
        // The network swallowed it. Nothing else goes out until the next
        // probe is due.
        assert!(matches!(watch.admit(t0 + 61 * S), Admit::Refuse(_)));
        assert!(matches!(watch.admit(t0 + 179 * S), Admit::Refuse(_)));
        assert_eq!(watch.admit(t0 + 180 * S), Admit::Probe);
    }

    #[test]
    fn one_accepted_request_ends_the_lockout() {
        let watch = AuthWatch::new(60 * S);
        let t0 = Instant::now();
        watch.refused(t0, "unauthorized");
        assert_eq!(watch.admit(t0 + 60 * S), Admit::Probe);
        watch.accepted();
        assert_eq!(watch.rejected(), None);
        assert_eq!(watch.admit(t0 + 61 * S), Admit::Send);
        assert!(watch.take_recovered());
        assert!(!watch.take_recovered(), "reported once");
        // A later refusal starts over with the short wait.
        watch.refused(t0 + 100 * S, "unauthorized");
        assert_eq!(watch.next_probe(), Some(t0 + 160 * S));
    }

    #[test]
    fn an_answer_that_was_under_way_cannot_reset_the_schedule() {
        let watch = AuthWatch::new(60 * S);
        let t0 = Instant::now();
        watch.refused(t0, "first");
        // Two more requests that were already in flight come back 401.
        watch.refused(t0 + S, "second");
        watch.refused(t0 + 2 * S, "third");
        assert_eq!(watch.next_probe(), Some(t0 + 60 * S));
        assert_eq!(watch.rejected().as_deref(), Some("third"));
    }

    #[test]
    fn a_refusal_is_confirmed_by_a_refused_probe_a_few_seconds_later() {
        let watch = AuthWatch::new(60 * S).with_confirm_delay(DEFAULT_CONFIRM_DELAY);
        let t0 = Instant::now();
        watch.refused(t0, "unauthorized");
        // Locked out at once, but not yet confirmed: no "enroll again".
        assert_eq!(watch.rejected().as_deref(), Some("unauthorized"));
        assert_eq!(watch.confirmed(), None);
        // Answers that were under way confirm nothing.
        watch.refused(t0 + S, "unauthorized");
        assert_eq!(watch.confirmed(), None);
        assert!(matches!(watch.admit(t0 + 4 * S), Admit::Refuse(_)));
        assert_eq!(watch.admit(t0 + 5 * S), Admit::Probe);
        watch.probe_refused(t0 + 5 * S, "unauthorized");
        assert_eq!(watch.confirmed().as_deref(), Some("unauthorized"));
        // From then on the usual schedule: 1, 2, 4 minutes apart.
        let mut probes = Vec::new();
        for second in 6..800u32 {
            let now = t0 + S * second;
            if watch.admit(now) == Admit::Probe {
                probes.push(second);
                watch.probe_refused(now, "unauthorized");
            }
        }
        assert_eq!(probes, [65, 185, 425]);
        // An accepted request ends it, confirmed or not.
        watch.accepted();
        assert_eq!(watch.confirmed(), None);
        assert_eq!(watch.rejected(), None);
    }

    #[test]
    fn a_probe_that_is_accepted_leaves_nothing_confirmed() {
        let watch = AuthWatch::new(60 * S).with_confirm_delay(DEFAULT_CONFIRM_DELAY);
        let t0 = Instant::now();
        watch.refused(t0, "unauthorized");
        assert_eq!(watch.admit(t0 + 5 * S), Admit::Probe);
        // The first 401 was a mistake of the moment.
        watch.accepted();
        assert_eq!(watch.confirmed(), None);
        assert_eq!(watch.admit(t0 + 6 * S), Admit::Send);
        // The confirmation delay is never longer than the probe delay.
        let quick =
            AuthWatch::new(Duration::from_millis(300)).with_confirm_delay(DEFAULT_CONFIRM_DELAY);
        quick.refused(t0, "unauthorized");
        assert_eq!(quick.next_probe(), Some(t0 + Duration::from_millis(300)));
    }

    #[test]
    fn probe_delays_double_up_to_the_cap() {
        let base = 60 * S;
        let secs: Vec<u64> = (0..8).map(|n| probe_delay(base, n).as_secs()).collect();
        assert_eq!(secs, [60, 120, 240, 480, 900, 900, 900, 900]);
        assert_eq!(probe_delay(base, u32::MAX), MAX_PROBE_DELAY);
        // A test's short base stays short.
        assert_eq!(probe_delay(Duration::from_millis(100), 0).as_millis(), 100);
    }
}

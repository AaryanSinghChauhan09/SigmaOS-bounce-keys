#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! SigmaOS-bounce-keys: bounce keys & slow keys accessibility filters.
//!
//! Two complementary keystroke filters (GNOME/ATK semantics):
//!
//! - **Bounce keys** — reject a keystroke whose press+release is
//!   shorter than `delay` ms (key "bounced"). Decision is made at
//!   release time; press is held pending.
//! - **Slow keys** — accept a press only after the key is held for
//!   `delay` ms; quick taps are ignored entirely.
//!
//! `KeyFilter` processes timestamped `KeyEvent`s and emits
//! `FilterEvent`s — pure logic, fully testable without evdev.
//!
//! GNOME backend: `org.gnome.desktop.a11y.keyboard` gsettings keys
//! (`bouncekeys-enable`, `bouncekeys-delay`, `slowkeys-enable`,
//! `slowkeys-delay`, `*-beep-*`). `SIGMAOS_GSETTINGS` overrides the
//! binary for tests.

use std::collections::BTreeMap;
use std::io;
use std::process::Command;

// ================= filter engine =================

/// Raw input event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    /// Linux input event type (1 = EV_KEY).
    pub ev_type: u16,
    /// Key code (KEY_* from linux/input-event-codes.h).
    pub code: u16,
    /// EV_KEY value: 0=release, 1=press, 2=repeat.
    pub value: i32,
    /// Timestamp in milliseconds (monotonic).
    pub time_ms: u64,
}

/// Emitted (post-filter) event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FilterEvent {
    /// Key code.
    pub code: u16,
    /// 1=down (accepted press), 0=up (accepted release).
    pub pressed: bool,
    /// Timestamp of the original event.
    pub time_ms: u64,
}

/// Filter mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Bounce keys: reject press+release faster than delay.
    Bounce,
    /// Slow keys: require hold ≥ delay before press registers.
    Slow,
}

/// Per-key pending state.
#[derive(Debug, Clone, Copy)]
enum Pending {
    /// Down seen, awaiting resolution.
    Down { down_ms: u64 },
    /// Slow-keys: down accepted (delay elapsed), awaiting release.
    Accepted,
}

/// Bounce/slow key filter.
#[derive(Debug)]
pub struct KeyFilter {
    mode: Mode,
    delay_ms: u64,
    /// Per-key pending state.
    pending: BTreeMap<u16, Pending>,
}

impl KeyFilter {
    /// New filter.
    pub fn new(mode: Mode, delay_ms: u64) -> Self {
        Self {
            mode,
            delay_ms,
            pending: BTreeMap::new(),
        }
    }

    /// Process one event; returns emitted events (0-2 per input).
    pub fn feed(&mut self, ev: KeyEvent) -> Vec<FilterEvent> {
        if ev.ev_type != 1 {
            return Vec::new(); // only EV_KEY
        }
        match self.mode {
            Mode::Bounce => self.feed_bounce(ev),
            Mode::Slow => self.feed_slow(ev),
        }
    }

    /// Periodic check (for slow-keys: emit pending presses whose
    /// hold time has elapsed). Call with current time.
    pub fn poll(&mut self, now_ms: u64) -> Vec<FilterEvent> {
        if self.mode != Mode::Slow {
            return Vec::new();
        }
        let mut out = Vec::new();
        let keys: Vec<u16> = self.pending.keys().copied().collect();
        for code in keys {
            if let Some(Pending::Down { down_ms }) = self.pending.get(&code) {
                if now_ms.saturating_sub(*down_ms) >= self.delay_ms {
                    self.pending.insert(code, Pending::Accepted);
                    out.push(FilterEvent {
                        code,
                        pressed: true,
                        time_ms: now_ms,
                    });
                }
            }
        }
        out
    }

    fn feed_bounce(&mut self, ev: KeyEvent) -> Vec<FilterEvent> {
        match ev.value {
            1 => {
                // press: hold pending
                self.pending.insert(
                    ev.code,
                    Pending::Down {
                        down_ms: ev.time_ms,
                    },
                );
                Vec::new()
            }
            0 => {
                // release: decide
                let Some(p) = self.pending.remove(&ev.code) else {
                    // release without press (e.g. filter started mid-hold)
                    return vec![FilterEvent {
                        code: ev.code,
                        pressed: false,
                        time_ms: ev.time_ms,
                    }];
                };
                let Pending::Down { down_ms } = p else {
                    return vec![FilterEvent {
                        code: ev.code,
                        pressed: false,
                        time_ms: ev.time_ms,
                    }];
                };
                let held = ev.time_ms.saturating_sub(down_ms);
                if held < self.delay_ms {
                    // bounce! drop both press and release
                    Vec::new()
                } else {
                    // legit press: emit down (at original time) + up
                    vec![
                        FilterEvent {
                            code: ev.code,
                            pressed: true,
                            time_ms: down_ms,
                        },
                        FilterEvent {
                            code: ev.code,
                            pressed: false,
                            time_ms: ev.time_ms,
                        },
                    ]
                }
            }
            2 => {
                // autorepeat: only pass if original press was accepted.
                // In bounce mode press isn't accepted until release, so
                // repeats during hold are speculative — pass them through
                // only if the key is still pending (will be validated on
                // release; a bounced key's repeats are dropped retroactively
                // in a real impl — here we emit them optimistically? No:
                // bounce keys drops the whole gesture, so drop repeats too).
                if self.pending.contains_key(&ev.code) {
                    Vec::new()
                } else {
                    vec![FilterEvent {
                        code: ev.code,
                        pressed: true,
                        time_ms: ev.time_ms,
                    }]
                }
            }
            _ => Vec::new(),
        }
    }

    fn feed_slow(&mut self, ev: KeyEvent) -> Vec<FilterEvent> {
        match ev.value {
            1 => {
                self.pending.insert(
                    ev.code,
                    Pending::Down {
                        down_ms: ev.time_ms,
                    },
                );
                Vec::new()
            }
            0 => {
                let Some(p) = self.pending.remove(&ev.code) else {
                    return vec![FilterEvent {
                        code: ev.code,
                        pressed: false,
                        time_ms: ev.time_ms,
                    }];
                };
                match p {
                    Pending::Accepted => vec![FilterEvent {
                        code: ev.code,
                        pressed: false,
                        time_ms: ev.time_ms,
                    }],
                    Pending::Down { down_ms } => {
                        // released before delay: reject entirely
                        if ev.time_ms.saturating_sub(down_ms) >= self.delay_ms {
                            // held long enough at release but poll never ran
                            vec![
                                FilterEvent {
                                    code: ev.code,
                                    pressed: true,
                                    time_ms: down_ms,
                                },
                                FilterEvent {
                                    code: ev.code,
                                    pressed: false,
                                    time_ms: ev.time_ms,
                                },
                            ]
                        } else {
                            Vec::new()
                        }
                    }
                }
            }
            2 => {
                // repeat events only meaningful after acceptance
                match self.pending.get(&ev.code) {
                    Some(Pending::Accepted) => vec![FilterEvent {
                        code: ev.code,
                        pressed: true,
                        time_ms: ev.time_ms,
                    }],
                    _ => Vec::new(),
                }
            }
            _ => Vec::new(),
        }
    }
}

// ================= GNOME gsettings backend =================

const SCHEMA: &str = "org.gnome.desktop.a11y.keyboard";

fn gsettings_bin() -> String {
    std::env::var("SIGMAOS_GSETTINGS").unwrap_or_else(|_| "gsettings".into())
}

/// Read a gsettings key.
pub fn gsettings_get(key: &str) -> io::Result<String> {
    let out = Command::new(gsettings_bin())
        .args(["get", SCHEMA, key])
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!("gsettings get {key} failed")));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Set a gsettings key.
pub fn gsettings_set(key: &str, value: &str) -> io::Result<()> {
    let st = Command::new(gsettings_bin())
        .args(["set", SCHEMA, key, value])
        .status()?;
    if !st.success() {
        return Err(io::Error::other(format!("gsettings set {key} failed")));
    }
    Ok(())
}

/// Bounce keys config from gsettings.
#[derive(Debug, Clone)]
pub struct BounceConfig {
    /// Enabled.
    pub enabled: bool,
    /// Delay ms.
    pub delay_ms: u64,
    /// Beep on reject.
    pub beep_reject: bool,
}

/// Slow keys config.
#[derive(Debug, Clone)]
pub struct SlowConfig {
    /// Enabled.
    pub enabled: bool,
    /// Delay ms.
    pub delay_ms: u64,
    /// Beep on accept/press/reject.
    pub beep_accept: bool,
    pub beep_press: bool,
    pub beep_reject: bool,
}

/// Load bounce config from gsettings.
pub fn load_bounce_config() -> io::Result<BounceConfig> {
    Ok(BounceConfig {
        enabled: parse_bool(&gsettings_get("bouncekeys-enable")?)?,
        delay_ms: parse_uint(&gsettings_get("bouncekeys-delay")?)?,
        beep_reject: parse_bool(&gsettings_get("bouncekeys-beep-reject")?)?,
    })
}

/// Load slow config.
pub fn load_slow_config() -> io::Result<SlowConfig> {
    Ok(SlowConfig {
        enabled: parse_bool(&gsettings_get("slowkeys-enable")?)?,
        delay_ms: parse_uint(&gsettings_get("slowkeys-delay")?)?,
        beep_accept: parse_bool(&gsettings_get("slowkeys-beep-accept")?)?,
        beep_press: parse_bool(&gsettings_get("slowkeys-beep-press")?)?,
        beep_reject: parse_bool(&gsettings_get("slowkeys-beep-reject")?)?,
    })
}

fn parse_bool(s: &str) -> io::Result<bool> {
    match s.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("bad bool: {s}"),
        )),
    }
}

fn parse_uint(s: &str) -> io::Result<u64> {
    s.trim()
        .trim_end_matches("u32")
        .trim()
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, format!("bad uint: {s}")))
}

/// Whether gsettings backend is usable.
pub fn gsettings_available() -> bool {
    Command::new(gsettings_bin())
        .args(["--version"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// List all a11y keyboard keys (for discovery).
pub fn list_a11y_keys() -> io::Result<Vec<String>> {
    let out = Command::new(gsettings_bin())
        .args(["list-keys", SCHEMA])
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other("list-keys failed"));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn ev(code: u16, value: i32, t: u64) -> KeyEvent {
        KeyEvent {
            ev_type: 1,
            code,
            value,
            time_ms: t,
        }
    }

    #[test]
    fn bounce_rejects_fast_tap() {
        let mut f = KeyFilter::new(Mode::Bounce, 500);
        // press+release in 100ms < 500ms delay → both dropped
        assert!(f.feed(ev(30, 1, 1000)).is_empty());
        assert!(f.feed(ev(30, 0, 1100)).is_empty());
        // slow press 800ms → emitted
        assert!(f.feed(ev(30, 1, 2000)).is_empty());
        let out = f.feed(ev(30, 0, 2800));
        assert_eq!(out.len(), 2);
        assert!(out[0].pressed);
        assert!(!out[1].pressed);
        assert_eq!(out[0].time_ms, 2000);
        assert_eq!(out[1].time_ms, 2800);
    }

    #[test]
    fn bounce_independent_keys() {
        let mut f = KeyFilter::new(Mode::Bounce, 300);
        f.feed(ev(30, 1, 0));
        f.feed(ev(48, 1, 10)); // different key
                               // release key 30 fast → dropped; key 48 slow → kept
        assert!(f.feed(ev(30, 0, 50)).is_empty());
        let out = f.feed(ev(48, 0, 500));
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn bounce_ignores_non_key_events() {
        let mut f = KeyFilter::new(Mode::Bounce, 100);
        let e = KeyEvent {
            ev_type: 0, // EV_SYN
            code: 0,
            value: 0,
            time_ms: 0,
        };
        assert!(f.feed(e).is_empty());
    }

    #[test]
    fn slow_requires_hold() {
        let mut f = KeyFilter::new(Mode::Slow, 500);
        assert!(f.feed(ev(30, 1, 1000)).is_empty());
        // tap released at 200ms → rejected entirely
        assert!(f.feed(ev(30, 0, 1200)).is_empty());
        // hold: press at 2000, poll at 2600 (600ms elapsed) → press emitted
        assert!(f.feed(ev(31, 1, 2000)).is_empty());
        assert!(f.poll(2400).is_empty()); // 400ms < 500
        let out = f.poll(2600);
        assert_eq!(out.len(), 1);
        assert!(out[0].pressed);
        assert_eq!(out[0].code, 31);
        // release → up emitted
        let out2 = f.feed(ev(31, 0, 3000));
        assert_eq!(out2.len(), 1);
        assert!(!out2[0].pressed);
    }

    #[test]
    fn slow_release_before_poll() {
        let mut f = KeyFilter::new(Mode::Slow, 500);
        f.feed(ev(30, 1, 1000));
        // released at 1700 (700ms held) without poll → emits both
        let out = f.feed(ev(30, 0, 1700));
        assert_eq!(out.len(), 2);
        assert!(out[0].pressed);
    }

    #[test]
    fn gsettings_live() {
        if !gsettings_available() {
            eprintln!("skip: gsettings unavailable");
            return;
        }
        if let Ok(b) = load_bounce_config() {
            eprintln!(
                "bounce: enabled={} delay={}ms beep={}",
                b.enabled, b.delay_ms, b.beep_reject
            );
        }
        if let Ok(s) = load_slow_config() {
            eprintln!("slow: enabled={} delay={}ms", s.enabled, s.delay_ms);
        }
        if let Ok(keys) = list_a11y_keys() {
            assert!(keys.iter().any(|k| k.contains("bouncekeys")));
        }
    }
}

#![forbid(unsafe_code)]
//! SigmaOS-bounce-keys — bounce/slow keys accessibility CLI.
//!
//! Commands:
//!   status                     show bounce+slow config (gsettings)
//!   bounce-get <key>           get bouncekeys-* value
//!   bounce-set <key> <val>     set bouncekeys-* value
//!   slow-get <key>             get slowkeys-* value
//!   slow-set <key> <val>       set slowkeys-* value
//!   enable-bounce [ms]         enable bounce keys (default 500ms)
//!   enable-slow [ms]           enable slow keys (default 1000ms)
//!   keys                       list a11y.keyboard gsettings keys
//!   simulate <mode> <script>   run filter over scripted events
//!     mode: bounce|slow; script lines: `code value time_ms`
//!
//! Env: SIGMAOS_GSETTINGS.

use std::process::ExitCode;

use bounce_keys::{
    gsettings_available, gsettings_get, gsettings_set, list_a11y_keys, load_bounce_config,
    load_slow_config, KeyEvent, KeyFilter, Mode,
};

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("sigmaos-bounce-keys: {msg}");
    ExitCode::from(1)
}

fn usage() -> ExitCode {
    eprintln!(
        "usage: sigmaos-bounce-keys <status|bounce-get|bounce-set|slow-get|slow-set|enable-bounce|enable-slow|keys|simulate> ..."
    );
    ExitCode::from(2)
}

fn need_gs() -> Result<(), ExitCode> {
    if gsettings_available() {
        Ok(())
    } else {
        Err(fail("gsettings not available"))
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else {
        return usage();
    };
    match cmd.as_str() {
        "status" => {
            if let Err(e) = need_gs() {
                return e;
            }
            match (load_bounce_config(), load_slow_config()) {
                (Ok(b), Ok(s)) => {
                    println!(
                        "bounce keys: {} (delay {}ms, beep-reject={})",
                        if b.enabled { "ON" } else { "off" },
                        b.delay_ms,
                        b.beep_reject
                    );
                    println!(
                        "slow keys:   {} (delay {}ms)",
                        if s.enabled { "ON" } else { "off" },
                        s.delay_ms
                    );
                    ExitCode::SUCCESS
                }
                (Err(e), _) | (_, Err(e)) => fail(format!("read config: {e}")),
            }
        }
        "bounce-get" | "bounce-set" | "slow-get" | "slow-set" => {
            if let Err(e) = need_gs() {
                return e;
            }
            let (prefix, is_set) = if cmd.starts_with("bounce") {
                ("bouncekeys", cmd == "bounce-set")
            } else {
                ("slowkeys", cmd == "slow-set")
            };
            let Some(key) = args.get(1) else {
                return usage();
            };
            let full = format!("{prefix}-{key}");
            if is_set {
                let Some(v) = args.get(2) else {
                    return usage();
                };
                match gsettings_set(&full, v) {
                    Ok(()) => {
                        println!("set {full} = {v}");
                        ExitCode::SUCCESS
                    }
                    Err(e) => fail(e),
                }
            } else {
                match gsettings_get(&full) {
                    Ok(v) => {
                        println!("{v}");
                        ExitCode::SUCCESS
                    }
                    Err(e) => fail(e),
                }
            }
        }
        "enable-bounce" | "enable-slow" => {
            if let Err(e) = need_gs() {
                return e;
            }
            let delay = args.get(1).and_then(|s| s.parse::<u64>().ok());
            let (en_key, delay_key, def) = if cmd == "enable-bounce" {
                ("bouncekeys-enable", "bouncekeys-delay", 500u64)
            } else {
                ("slowkeys-enable", "slowkeys-delay", 1000u64)
            };
            let d = delay.unwrap_or(def);
            if let Err(e) =
                gsettings_set(en_key, "true").and_then(|_| gsettings_set(delay_key, &d.to_string()))
            {
                return fail(e);
            }
            println!("enabled (delay {d}ms)");
            ExitCode::SUCCESS
        }
        "keys" => {
            if let Err(e) = need_gs() {
                return e;
            }
            match list_a11y_keys() {
                Ok(keys) => {
                    for k in keys {
                        println!("{k}");
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        "simulate" => {
            let (Some(mode_s), Some(script)) = (args.get(1), args.get(2)) else {
                return usage();
            };
            let mode = match mode_s.as_str() {
                "bounce" => Mode::Bounce,
                "slow" => Mode::Slow,
                _ => return fail("mode must be bounce|slow"),
            };
            let delay = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(500);
            let mut f = KeyFilter::new(mode, delay);
            let mut accepted = 0usize;
            for (ln, line) in script.lines().enumerate() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() < 3 {
                    return fail(format!("line {}: need 'code value time_ms'", ln + 1));
                }
                let Ok(code) = parts[0].parse::<u16>() else {
                    return fail(format!("line {}: bad code", ln + 1));
                };
                let Ok(value) = parts[1].parse::<i32>() else {
                    return fail(format!("line {}: bad value", ln + 1));
                };
                let Ok(t) = parts[2].parse::<u64>() else {
                    return fail(format!("line {}: bad time", ln + 1));
                };
                let ev = KeyEvent {
                    ev_type: 1,
                    code,
                    value,
                    time_ms: t,
                };
                for out in f.feed(ev) {
                    println!(
                        "emit {} code={} {}",
                        if out.pressed { "DOWN" } else { "UP  " },
                        out.code,
                        out.time_ms
                    );
                    accepted += 1;
                }
            }
            // drain slow-key pending
            let now = script
                .lines()
                .filter_map(|l| l.split_whitespace().nth(2)?.parse::<u64>().ok())
                .max()
                .unwrap_or(0)
                + delay
                + 1;
            for out in f.poll(now) {
                println!(
                    "emit {} code={} {}",
                    if out.pressed { "DOWN" } else { "UP  " },
                    out.code,
                    out.time_ms
                );
                accepted += 1;
            }
            println!("accepted={accepted} (delay {delay}ms, mode {mode_s})");
            ExitCode::SUCCESS
        }
        _ => usage(),
    }
}

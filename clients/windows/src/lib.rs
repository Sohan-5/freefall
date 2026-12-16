//! Freefall client for Windows.
//!
//! The session, protocol, safety and privacy rules come from
//! `freefall-client-core`. This crate adds the Windows backends:
//!
//! - capture: Windows.Graphics.Capture. Full screen (the default): one
//!   monitor item. Private mode (opt-in): one item per top-level window of
//!   the bound process (pid plus creation time), composited on black; no
//!   window, no frame ([`frame`], [`winlist`], `win::capture`).
//! - accessibility: UI Automation, one cache request on the target's own
//!   windows; password fields are never read ([`uia`], `win::ax`).
//! - input: UIA patterns (Invoke, Toggle, Select, Value, SetFocus) for
//!   element lines and posted window messages for raw lines in background
//!   mode, never moving the pointer ([`background`]); SendInput tagged with
//!   EVENT_TAG only in drive mode, refused while a modifier is held ([`keys`]).
//! - user monitor: low-level keyboard and mouse hooks; Esc twice stops
//!   everything, user input takes over ([`hooks`], `win::monitor`).
//!
//! Everything that decides something is OS-neutral and tested on any OS.
//! The `win` module only calls the Windows APIs and is compiled on Windows
//! (checked from a Mac with `make check-windows`).

pub mod background;
pub mod brain;
pub mod capture_mode;
pub mod frame;
pub mod hooks;
pub mod keys;
pub mod uia;
pub mod winlist;

#[cfg(windows)]
pub mod win;

use capture_mode::CaptureMode;
use freefall_client_core::fakes;
use freefall_client_core::runner::{self, Args, FAKE_TARGET, RunHooks};

pub const CLIENT_NAME: &str = concat!(
    "freefall-windows/",
    env!("CARGO_PKG_VERSION_MAJOR"),
    ".",
    env!("CARGO_PKG_VERSION_MINOR")
);

/// Shown before the first frame: what is shared, with whom, how Windows
/// shows it, and how to stop.
pub fn disclosure(a: &Args, mode: CaptureMode) -> String {
    let what = match &a.private {
        Some(name) => format!("only the windows of {name} (Private mode)"),
        None => "your full screen (display 1)".into(),
    };
    let border = if mode.system_border() {
        "Windows draws a yellow border around what is shared."
    } else {
        "Windows draws NO border around it: Windows.Graphics.Capture is not available here, \
         so the screen is shared through DXGI Desktop Duplication, as you allowed."
    };
    format!(
        "Freefall is sharing {what} with the brain at {} until this run ends. \
         {border} Press Esc twice to stop everything. \
         Esc twice may not reach Freefall while a window running as administrator has focus; \
         click another window first, or close this terminal to stop.",
        a.brain
    )
}

/// The binary: `--fake` runs the fake backends on any OS; otherwise the real
/// Windows backends (Windows only).
pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a = match runner::parse_args(&args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let print = |line: String| println!("{line}");
    let result = if a.fake {
        // --fake never starts a brain: it is the Start menu entry's check
        // for one that already answers.
        let backends = fakes::backends(a.private.as_ref().map(|_| FAKE_TARGET)).0;
        runner::run_with_output(CLIENT_NAME, &a, backends, RunHooks::fake(), print).map_err(explain)
    } else {
        run_real(&a, print)
    };
    runner::exit_code(result)
}

/// A real run, with the bundled brain started first when none listens
/// (public #1213), before anything is shared.
fn run_real(a: &Args, print: impl FnMut(String)) -> Result<(), String> {
    // Decided first: a run that cannot capture starts no brain, and the
    // disclosure names the path that will be used.
    let mode = planned_capture(a)?;
    let exe = std::env::current_exe().unwrap_or_default();
    let mut started = brain::ensure(&a.brain, &exe, brain::START_WAIT)?;
    if let Some(b) = &started {
        for note in b.notes() {
            eprintln!("brain: {note}");
        }
    }
    eprintln!("{}", disclosure(a, mode));
    let result = real(a, mode, print);
    match &mut started {
        // The brain this run started: if it died, its own output says why.
        Some(b) => result.map_err(|e| match b.exited() {
            Some(why) => format!("{e}\n{why}"),
            None => e,
        }),
        None => result.map_err(explain),
    }
}

/// "cannot reach the brain" alone does not say what to do: add how to start
/// one. Only for a brain this run did not start.
pub fn explain(error: String) -> String {
    if error.starts_with("cannot reach the brain:") {
        format!("{error}\n{}", brain::START_HINT)
    } else {
        error
    }
}

/// The capture path for a real run: Windows.Graphics.Capture, or the opt-in
/// Desktop Duplication fallback for full screen (public #1266).
#[cfg(windows)]
fn planned_capture(a: &Args) -> Result<CaptureMode, String> {
    win::init()?;
    let opt_in = std::env::var(capture_mode::FALLBACK_ENV).ok();
    capture_mode::choose(
        win::capture::wgc_supported(),
        a.private.is_some(),
        capture_mode::fallback_requested(opt_in.as_deref()),
    )
}

#[cfg(not(windows))]
fn planned_capture(_: &Args) -> Result<CaptureMode, String> {
    Ok(CaptureMode::Wgc)
}

#[cfg(windows)]
fn real(a: &Args, mode: CaptureMode, output: impl FnMut(String)) -> Result<(), String> {
    win::init()?;
    let target = a.private.as_deref().map(win::find_target).transpose()?;
    let backends = win::backends(target, a.mode == freefall_client_core::protocol::Mode::Background, mode)?;
    let monitor = win::monitor::Monitor::start()?;
    let hooks = RunHooks {
        // Unused without --private (full screen binds nothing).
        target: target.unwrap_or(FAKE_TARGET),
        // The session owns the monitor; the hooks come off when it ends.
        user_events: Box::new(move || monitor.drain()),
    };
    runner::run_with_output(CLIENT_NAME, a, backends, hooks, output)
}

#[cfg(not(windows))]
fn real(_: &Args, _: CaptureMode, _: impl FnMut(String)) -> Result<(), String> {
    let _ = RunHooks {
        target: FAKE_TARGET,
        user_events: Box::new(Vec::new),
    };
    Err("the real Windows backends run on Windows only; use --fake here".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_name_reports_the_package_release() {
        let release = CLIENT_NAME.strip_prefix("freefall-windows/").unwrap();
        assert!(release.split('.').eq(env!("CARGO_PKG_VERSION").split('.').take(2)));
    }

    #[test]
    fn the_disclosure_names_what_is_shared() {
        let full = runner::parse_args(&["--fake".to_string()]).unwrap();
        assert!(disclosure(&full, CaptureMode::Wgc).contains("full screen"));
        assert!(disclosure(&full, CaptureMode::Wgc).contains("Esc twice"));
        assert!(
            disclosure(&full, CaptureMode::Wgc).contains("running as administrator has focus"),
            "the hooks' known gap is said"
        );
        let private = runner::parse_args(&["--private".to_string(), "notepad".to_string()]).unwrap();
        assert!(disclosure(&private, CaptureMode::Wgc).contains("only the windows of notepad"));
    }

    #[test]
    fn the_disclosure_says_whether_windows_draws_its_border() {
        let full = runner::parse_args(&["--fake".to_string()]).unwrap();
        let wgc = disclosure(&full, CaptureMode::Wgc);
        assert!(wgc.contains("yellow border"), "{wgc}");
        let dup = disclosure(&full, CaptureMode::Duplication);
        assert!(!dup.contains("yellow border"), "{dup}");
        assert!(dup.contains("NO border"), "{dup}");
        assert!(dup.contains("Desktop Duplication"), "{dup}");
        assert!(dup.contains("Esc twice"), "how to stop is still said: {dup}");
    }

    #[test]
    fn a_refused_brain_says_how_to_start_one() {
        let refused = "cannot reach the brain: connection refused (os error 10061)".to_string();
        let explained = explain(refused.clone());
        assert!(explained.starts_with(&refused));
        assert!(explained.contains("freefall-brain.cmd"), "{explained}");
        assert!(explained.contains("--port"), "{explained}");
        let other = "handshake failed: bad response".to_string();
        assert_eq!(explain(other.clone()), other);
    }

    #[test]
    fn real_backends_say_where_they_run() {
        #[cfg(not(windows))]
        assert!(
            real(&runner::parse_args(&[]).unwrap(), CaptureMode::Wgc, |_| {})
                .unwrap_err()
                .contains("Windows only")
        );
    }
}

//! Which capture path a run uses, pure. Windows.Graphics.Capture (WGC) is the
//! default and the only path for Private mode. When WGC is not available
//! (public #1266: some VMs, remote sessions, stripped-down installs), the user
//! can opt in to DXGI Desktop Duplication for the full screen. Windows draws
//! no yellow border around a duplicated screen, so the fallback is never
//! chosen on its own and the disclosure line says so.

/// Set to `1` (or `true`, `yes`, `on`) to allow the full-screen fallback.
pub const FALLBACK_ENV: &str = "FREEFALL_CAPTURE_FALLBACK";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMode {
    /// Windows.Graphics.Capture: Windows draws its yellow border.
    Wgc,
    /// DXGI Desktop Duplication, full screen only: no system border.
    Duplication,
}

impl CaptureMode {
    /// Whether Windows itself shows that the screen is being captured.
    pub fn system_border(self) -> bool {
        self == CaptureMode::Wgc
    }
}

/// Whether the environment value opts in to the fallback. Anything else,
/// including a typo, keeps today's behavior.
pub fn fallback_requested(value: Option<&str>) -> bool {
    value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

/// The capture path for a run. WGC whenever it is supported. Without it,
/// Private mode refuses (it never widens to a whole monitor), and full screen
/// uses Desktop Duplication only when the user opted in.
pub fn choose(wgc_supported: bool, private: bool, fallback: bool) -> Result<CaptureMode, String> {
    if wgc_supported {
        return Ok(CaptureMode::Wgc);
    }
    if private {
        return Err(
            "capture: Private mode needs Windows.Graphics.Capture, which is not supported here \
             (Windows 10 1903 or later); it never falls back to capturing a whole monitor"
                .into(),
        );
    }
    if !fallback {
        return Err(format!(
            "capture: Windows.Graphics.Capture is not supported here (Windows 10 1903 or later). \
             To share the full screen through DXGI Desktop Duplication instead, without Windows' \
             yellow capture border, set {FALLBACK_ENV}=1"
        ));
    }
    Ok(CaptureMode::Duplication)
}

/// Clockwise quarter turns for a DXGI_MODE_ROTATION value (as its plain
/// number, so this runs on any OS): IDENTITY 1 and UNSPECIFIED 0 need none,
/// ROTATE90 2, ROTATE180 3 and ROTATE270 4 need one, two and three.
pub fn quarter_turns(dxgi_rotation: i32) -> u32 {
    match dxgi_rotation {
        2 => 1,
        3 => 2,
        4 => 3,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dxgi_rotations_map_to_clockwise_quarter_turns() {
        assert_eq!(quarter_turns(0), 0, "unspecified");
        assert_eq!(quarter_turns(1), 0, "identity");
        assert_eq!(quarter_turns(2), 1);
        assert_eq!(quarter_turns(3), 2);
        assert_eq!(quarter_turns(4), 3);
        assert_eq!(quarter_turns(99), 0);
    }

    #[test]
    fn wgc_is_used_whenever_it_is_supported() {
        for private in [false, true] {
            for fallback in [false, true] {
                assert_eq!(choose(true, private, fallback), Ok(CaptureMode::Wgc));
            }
        }
    }

    #[test]
    fn without_wgc_and_without_opt_in_the_run_stops_and_says_how_to_opt_in() {
        let e = choose(false, false, false).unwrap_err();
        assert!(
            e.starts_with("capture: Windows.Graphics.Capture is not supported here"),
            "{e}"
        );
        assert!(e.contains(FALLBACK_ENV), "{e}");
        assert!(e.contains("yellow"), "the missing border is said before opting in: {e}");
    }

    #[test]
    fn without_wgc_private_mode_refuses_even_when_opted_in() {
        for fallback in [false, true] {
            let e = choose(false, true, fallback).unwrap_err();
            assert!(e.contains("Private mode"), "{e}");
            assert!(e.contains("never falls back"), "{e}");
        }
    }

    #[test]
    fn without_wgc_an_opted_in_full_screen_run_duplicates_the_output() {
        assert_eq!(choose(false, false, true), Ok(CaptureMode::Duplication));
    }

    #[test]
    fn only_duplication_lacks_the_system_border() {
        assert!(CaptureMode::Wgc.system_border());
        assert!(!CaptureMode::Duplication.system_border());
    }

    #[test]
    fn only_clear_yes_values_opt_in() {
        for yes in ["1", "true", "TRUE", " yes ", "On"] {
            assert!(fallback_requested(Some(yes)), "{yes:?}");
        }
        for no in ["", "0", "false", "no", "off", "2", "yes please", "ture"] {
            assert!(!fallback_requested(Some(no)), "{no:?}");
        }
        assert!(!fallback_requested(None));
    }
}

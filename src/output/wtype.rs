//! wtype-based text output
//!
//! Uses wtype to simulate keyboard input on Wayland. This is the preferred
//! method on Wayland because:
//! - No daemon required (unlike ydotool)
//! - Better Unicode/CJK support
//!
//! Requires:
//! - wtype installed
//! - Running on Wayland (WAYLAND_DISPLAY set)

use super::nixy_wtype;
use super::TextOutput;
use crate::error::OutputError;

/// wtype-based text output
pub struct WtypeOutput {
    /// Whether to send Enter key after output
    auto_submit: bool,
    /// Text to append after transcription (before auto_submit)
    append_text: Option<String>,
    /// Delay between keystrokes in milliseconds
    type_delay_ms: u32,
    /// Delay before typing starts (ms), allows virtual keyboard to initialize
    pre_type_delay_ms: u32,
    /// Not supported, see [`UNSUPPORTED`]: only refused with a clear reason
    shift_enter_newlines: bool,
}

/// Why this driver uses none of wtype's key options (`-k`, `-M`, `-P`): with
/// one of them, wtype 0.5 can give a typed letter the key code of a key such as
/// Escape (atx/wtype#71).
const UNSUPPORTED: &str = "Nixy's wtype driver can not press keys safely with wtype 0.5";

impl WtypeOutput {
    /// Create a new wtype output
    pub fn new(
        auto_submit: bool,
        append_text: Option<String>,
        type_delay_ms: u32,
        pre_type_delay_ms: u32,
        shift_enter_newlines: bool,
        shift_prefix: bool,
    ) -> Self {
        if shift_enter_newlines {
            tracing::warn!(
                "[output] shift_enter_newlines has no effect: {UNSUPPORTED}. \
                 A transcript with a line break is copied instead of typed"
            );
        }
        if shift_prefix {
            tracing::warn!("[output] wtype_shift_prefix has no effect: {UNSUPPORTED}");
        }
        Self {
            auto_submit,
            append_text,
            type_delay_ms,
            pre_type_delay_ms,
            shift_enter_newlines,
        }
    }
}

#[async_trait::async_trait]
impl TextOutput for WtypeOutput {
    async fn output(&self, text: &str) -> Result<(), OutputError> {
        if text.is_empty() {
            return Ok(());
        }
        if self.shift_enter_newlines && text.contains('\n') {
            return Err(OutputError::InjectionFailed(format!(
                "shift_enter_newlines: {UNSUPPORTED}"
            )));
        }

        nixy_wtype::type_text(
            text,
            self.append_text.as_deref(),
            self.auto_submit,
            self.pre_type_delay_ms,
            self.type_delay_ms,
        )
        .await
    }

    async fn is_available(&self) -> bool {
        // Just check if wtype exists in PATH
        // Don't check WAYLAND_DISPLAY - systemd services may not have it
        // wtype will fail naturally if Wayland isn't available
        super::on_path("wtype")
    }

    fn name(&self) -> &'static str {
        "wtype"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_new() {
        let output = WtypeOutput::new(false, None, 0, 0, false, false);
        assert!(!output.auto_submit);
        assert_eq!(output.type_delay_ms, 0);
        assert_eq!(output.pre_type_delay_ms, 0);
        assert!(!output.shift_enter_newlines);
    }

    #[test]
    fn test_new_with_enter() {
        let output = WtypeOutput::new(true, None, 0, 0, false, false);
        assert!(output.auto_submit);
    }

    #[test]
    fn test_new_with_type_delay() {
        let output = WtypeOutput::new(false, None, 50, 0, false, false);
        assert!(!output.auto_submit);
        assert_eq!(output.type_delay_ms, 50);
        assert_eq!(output.pre_type_delay_ms, 0);
    }

    #[test]
    fn test_new_with_pre_type_delay() {
        let output = WtypeOutput::new(false, None, 0, 200, false, false);
        assert_eq!(output.type_delay_ms, 0);
        assert_eq!(output.pre_type_delay_ms, 200);
    }

    /// The refusal comes before any check of the desktop, so nothing runs.
    #[tokio::test]
    async fn a_line_break_as_shift_enter_is_refused_with_the_reason() {
        let output = WtypeOutput::new(false, None, 0, 0, true, false);
        let error = output.output("one\ntwo").await.unwrap_err().to_string();
        assert!(error.contains("shift_enter_newlines"), "{error}");
        assert!(error.contains(UNSUPPORTED), "{error}");
    }

    #[test]
    fn an_option_without_effect_is_logged() {
        let test = "output::wtype::tests::an_option_without_effect_is_logged";
        if !crate::test_support::own_process(test, |_| {}) {
            return;
        }
        let log = crate::test_support::LogCapture::at(tracing::Level::WARN);
        WtypeOutput::new(false, None, 0, 0, false, false);
        assert_eq!(log.text(), "");
        WtypeOutput::new(false, None, 0, 0, true, true);
        for option in ["shift_enter_newlines", "wtype_shift_prefix"] {
            assert!(log.text().contains(&format!("{option} has no effect")));
        }
    }
}

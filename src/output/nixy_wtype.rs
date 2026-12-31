//! Nixy's safety boundary around typing a transcript with wtype.
//!
//! Every check runs before a key is sent, and every refusal is an error, so
//! the output chain moves on to the clipboard with the whole transcript.
use super::wtype::WtypeOutput;
use super::TextOutput;
use crate::error::OutputError;
use serde_json::Value;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::time::Duration;
use tokio::process::Command;

/// Why this driver uses none of wtype's key options (`-k`, `-M`, `-P`): with
/// one of them, wtype 0.5 can give a typed letter the key code of a key such as
/// Escape (atx/wtype#71).
const UNSUPPORTED: &str = "Nixy's wtype driver can not press keys safely with wtype 0.5";

/// The wtype driver of the output chain. Voxtype's own [`WtypeOutput`] types
/// without these checks, so nothing but [`run_wtype`] uses it.
pub(super) struct GuardedWtype {
    auto_submit: bool,
    append_text: Option<String>,
    type_delay_ms: u32,
    pre_type_delay_ms: u32,
    /// Not supported, see [`UNSUPPORTED`]: only refused with a clear reason
    shift_enter_newlines: bool,
}

impl GuardedWtype {
    /// Takes what [`WtypeOutput::new`] takes.
    pub(super) fn new(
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
                 A transcript with a line break is not typed"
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
impl TextOutput for GuardedWtype {
    async fn output(&self, text: &str) -> Result<(), OutputError> {
        if text.is_empty() {
            return Ok(());
        }
        if self.shift_enter_newlines && text.contains('\n') {
            return Err(OutputError::InjectionFailed(format!(
                "shift_enter_newlines: {UNSUPPORTED}"
            )));
        }
        type_text(
            text,
            self.append_text.as_deref(),
            self.auto_submit,
            self.pre_type_delay_ms,
            self.type_delay_ms,
        )
        .await
    }

    async fn is_available(&self) -> bool {
        super::on_path("wtype")
    }

    fn name(&self) -> &'static str {
        "wtype"
    }
}

fn unavailable(reason: &str) -> OutputError {
    OutputError::InjectionFailed(format!("{reason}; use clipboard fallback"))
}

fn validate_text(text: &str, append: Option<&str>) -> Result<(), OutputError> {
    for character in text.chars().chain(append.unwrap_or("").chars()) {
        // A newline presses Enter, and other control characters can act as
        // terminal shortcuts. Speech must never submit or run anything.
        if character.is_control() {
            return Err(unavailable("Dictation contains control characters"));
        }
        // Chromium keeps 16 bits of a character typed through a virtual
        // keyboard: U+1F680 arrives as U+F680.
        if character > '\u{FFFF}' {
            return Err(unavailable("Dictation contains characters above U+FFFF"));
        }
    }
    Ok(())
}

// Hyprland merges the locked modifiers of every keyboard into what it sends
// the focused client, wtype's own keyboard included, and Chromium then
// capitalises the text. So one lit Caps Lock anywhere is enough to refuse.
fn check_caps_lock(devices: &Value) -> Result<(), OutputError> {
    let keyboards = devices["keyboards"]
        .as_array()
        .filter(|keyboards| !keyboards.is_empty())
        .ok_or_else(|| unavailable("No keyboard reported"))?;
    if keyboards
        .iter()
        .any(|keyboard| keyboard["capsLock"].as_bool() != Some(false))
    {
        return Err(unavailable("Caps Lock is active or unknown"));
    }
    Ok(())
}

// X11 windows do not follow wtype's temporary keymap: "hello" arrives as
// "12334". No active window (an empty object) is refused as unknown.
fn check_window(window: &Value) -> Result<(), OutputError> {
    match window["xwayland"].as_bool() {
        Some(false) => Ok(()),
        Some(true) => Err(unavailable("The active window uses XWayland")),
        None => Err(unavailable("Unknown active window")),
    }
}

async fn query(what: &str) -> Result<Value, OutputError> {
    let mut command = Command::new("hyprctl");
    command.args(["-j", what]).kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(1), command.output())
        .await
        .map_err(|_| unavailable("Compositor query timed out"))?
        .map_err(|_| unavailable("Cannot query the compositor"))?;
    if !output.status.success() {
        return Err(unavailable("Compositor query failed"));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|_| unavailable("Invalid compositor query response"))
}

/// Type the transcript, its suffix and an optional Enter in one wtype call.
async fn type_text(
    text: &str,
    append: Option<&str>,
    submit: bool,
    pre_type_delay_ms: u32,
    type_delay_ms: u32,
) -> Result<(), OutputError> {
    validate_text(text, append)?;
    check_caps_lock(&query("devices").await?)?;
    check_window(&query("activewindow").await?)?;

    let mut input = format!("{text}{}", append.unwrap_or(""));
    if submit {
        // The owner asked for this Enter. "-k Return" would send key code 1,
        // which Hyprland reads as Escape: it ends the shortcut guard and the
        // application never sees Enter.
        input.push('\n');
    }

    // Declared before the child, so a cancelled task kills wtype first and
    // only then gives the compositor its shortcuts back.
    let _shortcuts = ShortcutGuard::acquire().await?;
    run_wtype(&input, pre_type_delay_ms, type_delay_ms).await
}

/// Type `input` with Voxtype's own call of wtype: one process, the text on
/// stdin, a UTF-8 locale. Only for a caller that checked the text and holds a
/// [`ShortcutGuard`].
async fn run_wtype(
    input: &str,
    pre_type_delay_ms: u32,
    type_delay_ms: u32,
) -> Result<(), OutputError> {
    WtypeOutput::new(false, None, type_delay_ms, pre_type_delay_ms, false, false)
        .run_wtype_stdin(input, true)
        .await
        .map_err(|error| match error {
            OutputError::WtypeNotFound => error,
            // Without wtype's own message, which can name a character of the
            // transcript.
            _ => unavailable("wtype failed"),
        })
}

// Keep the submap lifetime inside the typing operation, including early errors
// and task cancellation. Hyprland also watches this anonymous file handle:
// closing it recovers the submap even if the cleanup IPC request never arrives.
// A token distinguishes a later operation that reuses the same descriptor.
struct ShortcutGuard {
    owner: Option<std::fs::File>,
    token: String,
}

impl ShortcutGuard {
    async fn acquire() -> Result<Self, OutputError> {
        let token = uuid::Uuid::new_v4().to_string();
        let owner =
            tempfile::tempfile().map_err(|_| unavailable("Cannot create dictation guard owner"))?;
        let inode = owner
            .metadata()
            .map_err(|_| unavailable("Cannot inspect dictation guard owner"))?
            .ino();
        let begin = format!(
            "return require(\"configs.bindings.dictation\").begin({}, {}, \"{}\", \"{}\")",
            std::process::id(),
            owner.as_raw_fd(),
            token,
            inode
        );
        // Construct before sending begin: a lost acknowledgement or cancellation
        // must close the handle and attempt cleanup too.
        let guard = Self {
            owner: Some(owner),
            token,
        };
        let mut command = Command::new("hyprctl");
        command.args(["eval", &begin]).kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(2), command.output())
            .await
            .map_err(|_| unavailable("Dictation guard timed out"))?
            .map_err(|_| unavailable("Cannot activate dictation guard"))?;
        if !output.status.success() || String::from_utf8_lossy(&output.stdout).trim() != "ok" {
            return Err(unavailable("Dictation guard was not acknowledged"));
        }
        Ok(guard)
    }
}

impl Drop for ShortcutGuard {
    fn drop(&mut self) {
        // Close first so the compositor's watchdog can recover independently
        // of IPC, including while this bounded best-effort request is stalled.
        drop(self.owner.take());
        let finish = format!(
            "require(\"configs.bindings.dictation\").finish(\"{}\")",
            self.token
        );
        let result = std::process::Command::new("timeout")
            .args(["2", "hyprctl", "eval", &finish])
            .output();
        if !matches!(result, Ok(ref output) if output.status.success()
            && String::from_utf8_lossy(&output.stdout).trim() == "ok")
        {
            tracing::warn!("Dictation guard cleanup was not acknowledged; compositor watchdog will restore shortcuts");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_controls_and_wide_characters_in_text_and_suffix() {
        for text in [
            "hello\nworld",
            "hello\rworld",
            "\t",
            "\0",
            "\u{1b}",
            "\u{7f}",
            "\u{85}",
            "ship it \u{1F680}",
            "\u{10000}",
        ] {
            assert!(validate_text(text, None).is_err());
            assert!(validate_text("hello", Some(text)).is_err());
        }
        assert!(validate_text("yesterday: Grüße, 日本語!", Some(" ")).is_ok());
        assert!(validate_text("\u{FFFD}", None).is_ok());
    }

    #[test]
    fn caps_lock_on_any_or_unknown_keyboard_is_refused() {
        let keyboards = |caps: Value| json!({ "keyboards": caps });
        let off = json!({ "main": true, "capsLock": false });
        assert!(check_caps_lock(&keyboards(json!([off]))).is_ok());
        for other in [json!({ "capsLock": true }), json!({})] {
            assert!(check_caps_lock(&keyboards(json!([off, other]))).is_err());
        }
        assert!(check_caps_lock(&keyboards(json!([]))).is_err());
        assert!(check_caps_lock(&json!({})).is_err());
    }

    #[test]
    fn only_a_known_wayland_window_is_typed_into() {
        assert!(check_window(&json!({ "xwayland": false })).is_ok());
        for window in [
            json!({ "xwayland": true }),
            json!({ "xwayland": 0 }),
            json!({}),
            json!([]),
        ] {
            assert!(check_window(&window).is_err());
        }
    }

    /// The refusal comes before any check of the desktop, so nothing runs.
    #[tokio::test]
    async fn a_line_break_as_shift_enter_is_refused_with_the_reason() {
        let output = GuardedWtype::new(false, None, 0, 0, true, false);
        let error = output.output("one\ntwo").await.unwrap_err().to_string();
        assert!(error.contains("shift_enter_newlines"), "{error}");
        assert!(error.contains(UNSUPPORTED), "{error}");
    }

    #[test]
    fn an_option_without_effect_is_logged() {
        let test = "output::nixy_wtype::tests::an_option_without_effect_is_logged";
        if !crate::test_support::own_process(test, |_| {}) {
            return;
        }
        let log = crate::test_support::LogCapture::at(tracing::Level::WARN);
        GuardedWtype::new(false, None, 0, 0, false, false);
        assert_eq!(log.text(), "");
        GuardedWtype::new(false, None, 0, 0, true, true);
        for option in ["shift_enter_newlines", "wtype_shift_prefix"] {
            assert!(log.text().contains(&format!("{option} has no effect")));
        }
    }
}

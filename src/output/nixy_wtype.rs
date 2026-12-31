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

pub(super) fn unavailable(reason: &str) -> OutputError {
    OutputError::InjectionFailed(format!("{reason}; use clipboard fallback"))
}

pub(super) fn validate_text(text: &str, append: Option<&str>) -> Result<(), OutputError> {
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

fn check_lock(locked: &Value) -> Result<(), OutputError> {
    match locked["locked"].as_bool() {
        Some(false) => Ok(()),
        Some(true) => Err(unavailable("The screen is locked")),
        None => Err(unavailable("Unknown screen lock state")),
    }
}

/// Keys that can turn typed letters into shortcuts of the focused application.
/// Hyprland adds the modifiers held on any keyboard to what wtype sends. In
/// tests, a held Ctrl closed a Chromium window and a held Alt lost the text;
/// GTK, Qt and a terminal were not affected. Shift and Super are not here:
/// the text came out right in all of them, with the compositor's own shortcuts
/// off.
const SHORTCUT_KEYS: [&str; 7] = [
    "Control_L",
    "Control_R",
    "Alt_L",
    "Alt_R",
    "Meta_L",
    "Meta_R",
    // AltGr, on the layouts that have one.
    "ISO_Level3_Shift",
];

const KEY_HELD: &str = "nixy: held";

/// Refuses while a Ctrl or Alt key is down. Hyprland names keys by the layout
/// and options in its own settings, so a Caps Lock that is set to be Ctrl
/// counts as Ctrl.
async fn check_held_keys() -> Result<(), OutputError> {
    let keys = SHORTCUT_KEYS.map(|key| format!("\"{key}\"")).join(", ");
    let check = format!(
        "for _, key in ipairs({{ {keys} }}) do assert(not hl.is_key_down(key), \"{KEY_HELD}\") end"
    );
    let answer = eval(&check, "Compositor query").await?;
    // An error repeats the code it came from, so only its end is the answer.
    match answer.as_str() {
        "ok" => Ok(()),
        held if held.ends_with(&format!(": {KEY_HELD}")) => Err(unavailable("Ctrl or Alt is held")),
        _ => Err(unavailable("Unknown keyboard state")),
    }
}

/// Everything that must be true before a key is sent, asked at once, because a
/// live dictation asks between the pieces of a sentence. Returns the window.
async fn check_desktop() -> Result<Value, OutputError> {
    let (devices, window, locked, held) = tokio::join!(
        query("devices"),
        query("activewindow"),
        query("locked"),
        check_held_keys()
    );
    check_lock(&locked?)?;
    let window = window?;
    check_window(&window)?;
    check_caps_lock(&devices?)?;
    held?;
    Ok(window)
}

fn address(window: &Value) -> Option<String> {
    window["address"].as_str().map(str::to_owned)
}

/// The address of the window that is ready to be typed into.
pub(super) async fn ready_window() -> Result<String, OutputError> {
    address(&check_desktop().await?).ok_or_else(|| unavailable("Unknown active window"))
}

/// The address of the window with the focus, whether or not it may be typed
/// into.
pub(super) async fn focused_window() -> Option<String> {
    address(&query("activewindow").await.ok()?)
}

/// What Hyprland answers to a piece of Lua: "ok", or an error message.
async fn eval(code: &str, what: &str) -> Result<String, OutputError> {
    let mut command = Command::new("hyprctl");
    command.args(["eval", code]).kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(2), command.output())
        .await
        .map_err(|_| unavailable(&format!("{what} timed out")))?
        .map_err(|_| unavailable(&format!("{what} failed")))?;
    let answer = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if output.status.success() {
        Ok(answer)
    } else {
        Ok(format!("failed: {answer}"))
    }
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
    check_desktop().await?;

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
pub(super) async fn run_wtype(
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
pub(super) struct ShortcutGuard {
    owner: Option<std::fs::File>,
    token: String,
}

impl ShortcutGuard {
    pub(super) async fn acquire() -> Result<Self, OutputError> {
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
        if eval(&begin, "Dictation guard").await? != "ok" {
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
    fn a_locked_or_unknown_screen_is_refused() {
        assert!(check_lock(&json!({ "locked": false })).is_ok());
        for screen in [json!({ "locked": true }), json!({}), json!("false")] {
            assert!(check_lock(&screen).is_err());
        }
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

    /// Batch output, with hyprctl and wtype played by scripts.
    #[tokio::test]
    async fn nothing_is_typed_on_a_locked_screen_or_with_ctrl_held() {
        use std::os::unix::fs::PermissionsExt;
        let test =
            "output::nixy_wtype::tests::nothing_is_typed_on_a_locked_screen_or_with_ctrl_held";
        // Its own process: it changes PATH, and no other test's child can hold
        // a script open for writing while it is run.
        if !crate::test_support::own_process(test, |_| {}) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        for (name, script) in [
            (
                "hyprctl",
                r#"#!/bin/sh
case "$*" in
"-j devices") echo '{"keyboards": [{"capsLock": false}]}' ;;
"-j activewindow") echo '{"class": "fixture", "xwayland": false}' ;;
"-j locked") echo "$LOCKED" ;;
*is_key_down*) echo "$KEYS"; [ "$KEYS" = ok ] ;;
*.begin\(* | *.finish\(*) echo ok ;;
*) exit 8 ;;
esac
"#,
            ),
            ("wtype", "#!/bin/sh\ncat > \"$TYPED\"\n"),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = std::env::var("PATH").unwrap_or_default();
        std::env::set_var("PATH", format!("{}:{path}", dir.path().display()));
        let typed = dir.path().join("typed");
        std::env::set_var("TYPED", &typed);

        // The chain that the daemon builds, so this also shows that Voxtype's
        // own driver, which would type here, is not in it.
        let chain = crate::output::create_output_chain(&crate::config::OutputConfig {
            auto_submit: true,
            fallback_to_clipboard: false,
            driver_order: Some(vec![crate::config::OutputDriver::Wtype]),
            ..Default::default()
        });
        assert_eq!(chain.len(), 1);

        let (free, held) = (r#"{"locked": false}"#, "error: 1: nixy: held");
        for (locked, keys, refusal) in [
            (free, "ok", None),
            (r#"{"locked": true}"#, "ok", Some("The screen is locked")),
            ("{}", "ok", Some("Unknown screen lock state")),
            (free, held, Some("Ctrl or Alt is held")),
            (
                free,
                "error: no such function",
                Some("Unknown keyboard state"),
            ),
        ] {
            std::env::set_var("LOCKED", locked);
            std::env::set_var("KEYS", keys);
            let result = chain[0].output("hello").await;
            match refusal {
                None => {
                    result.unwrap();
                    assert_eq!(std::fs::read_to_string(&typed).unwrap(), "hello\n");
                    std::fs::remove_file(&typed).unwrap();
                }
                Some(reason) => {
                    let error = result.unwrap_err().to_string();
                    assert!(error.contains(reason), "{error}");
                    assert!(!typed.exists(), "typed although: {reason}");
                }
            }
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

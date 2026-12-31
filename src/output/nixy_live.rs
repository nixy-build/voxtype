//! Nixy's policy for typing a live dictation.
//!
//! Sentences arrive while the user goes on working: they may switch windows,
//! hold Ctrl, or lock the screen in the middle of one. So the text is typed by
//! a task of its own, in short pieces, and everything that `nixy_wtype` checks
//! is checked again before each piece. The daemon only hands text over, and
//! stays free to act on a stop or a cancel.
//!
//! - Nothing is ever erased, and nothing is typed twice. A piece leaves the
//!   text before it is typed, so one that a focus change cut short is gone.
//! - Text that may not be typed now is kept, in order, and tried again as soon
//!   as the reason is over. After [`HOLD`] the dictation stops.
//! - Whatever is still not typed when the dictation ends goes to the clipboard,
//!   once. This is the only place that copies.
//! - A cancel throws the rest away.
use super::nixy_wtype::{self, ShortcutGuard};
use super::{clipboard::ClipboardOutput, TextOutput};
use crate::error::OutputError;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// How long text may wait before the dictation stops.
const HOLD: Duration = Duration::from_secs(30);

/// How often waiting text is tried again.
const RETRY: Duration = Duration::from_millis(500);

/// How long text waits before the user is told. Most shortcuts are shorter.
const NOTICE_AFTER: Duration = Duration::from_secs(2);

/// Characters typed between two checks, about a fifth of a second.
const PIECE_CHARS: usize = 40;

/// What the policy needs from the session. Tests stand in for it.
#[async_trait::async_trait]
pub(crate) trait Desktop: Send + Sync {
    /// The window that may be typed into now, or why none may.
    async fn ready_window(&self) -> Result<String, OutputError>;
    /// The window with the focus, whether or not it may be typed into.
    async fn focused_window(&self) -> Option<String>;
    /// Keep the compositor's shortcuts off until the result is dropped.
    async fn suppress_shortcuts(&self) -> Result<Box<dyn Send>, OutputError>;
    async fn type_piece(&self, text: &str) -> Result<(), OutputError>;
    async fn copy(&self, text: &str) -> Result<(), OutputError>;
}

struct Hyprland {
    pre_type_delay_ms: u32,
    type_delay_ms: u32,
}

#[async_trait::async_trait]
impl Desktop for Hyprland {
    async fn ready_window(&self) -> Result<String, OutputError> {
        nixy_wtype::ready_window().await
    }

    async fn focused_window(&self) -> Option<String> {
        nixy_wtype::focused_window().await
    }

    async fn suppress_shortcuts(&self) -> Result<Box<dyn Send>, OutputError> {
        Ok(Box::new(ShortcutGuard::acquire().await?))
    }

    async fn type_piece(&self, text: &str) -> Result<(), OutputError> {
        nixy_wtype::run_wtype(text, self.pre_type_delay_ms, self.type_delay_ms).await
    }

    async fn copy(&self, text: &str) -> Result<(), OutputError> {
        ClipboardOutput::new(None).output(text).await
    }
}

/// Where the typing of a live dictation stands.
#[derive(Debug, Clone, Default, PartialEq)]
enum Status {
    #[default]
    Typing,
    Waiting {
        since: Instant,
        reason: String,
        noticed: bool,
    },
    /// Nothing is typed any more. The dictation should stop.
    GaveUp,
}

/// What became of the text that was not typed.
#[derive(Debug, PartialEq)]
pub enum Rest {
    None,
    Copied,
    Lost(String),
}

/// The typing of one live dictation. Dropping it cancels.
pub struct LiveTyping {
    task: JoinHandle<Rest>,
    finish: Option<oneshot::Sender<()>>,
    status: Arc<Mutex<Status>>,
}

impl LiveTyping {
    /// Start typing for a session, and the output to give its text to.
    pub fn start(pre_type_delay_ms: u32, type_delay_ms: u32) -> (Self, Box<dyn TextOutput>) {
        Self::on(Arc::new(Hyprland {
            pre_type_delay_ms,
            type_delay_ms,
        }))
    }

    pub(crate) fn on(desktop: Arc<dyn Desktop>) -> (Self, Box<dyn TextOutput>) {
        let (text_tx, text_rx) = mpsc::unbounded_channel();
        let (finish_tx, finish_rx) = oneshot::channel();
        let status = Arc::new(Mutex::new(Status::Typing));
        let typist = Typist {
            desktop,
            text: String::new(),
            window: None,
            status: status.clone(),
        };
        let live = Self {
            task: tokio::spawn(typist.run(text_rx, finish_rx)),
            finish: Some(finish_tx),
            status,
        };
        (live, Box::new(LiveOutput(text_tx)))
    }

    /// Nothing is typed any more, and the dictation should stop.
    pub fn gave_up(&self) -> bool {
        *lock(&self.status) == Status::GaveUp
    }

    #[cfg(test)]
    pub(crate) fn is_waiting(&self) -> bool {
        matches!(*lock(&self.status), Status::Waiting { .. })
    }

    /// Why text has been waiting for a while, once for each wait.
    pub fn notice(&self) -> Option<String> {
        match &mut *lock(&self.status) {
            Status::Waiting {
                since,
                reason,
                noticed,
            } if !*noticed && since.elapsed() >= NOTICE_AFTER => {
                *noticed = true;
                Some(reason.clone())
            }
            _ => None,
        }
    }

    /// The dictation is over: type what is left, or copy it.
    pub async fn finish(mut self) -> Rest {
        if let Some(finish) = self.finish.take() {
            let _ = finish.send(());
        }
        match (&mut self.task).await {
            Ok(rest) => rest,
            Err(error) => Rest::Lost(error.to_string()),
        }
    }

    /// Stop typing now and forget the rest. Returns when the running piece is
    /// killed and the compositor has its shortcuts back.
    pub async fn cancel(mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
    }
}

impl Drop for LiveTyping {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn lock(status: &Mutex<Status>) -> std::sync::MutexGuard<'_, Status> {
    status.lock().unwrap_or_else(|error| error.into_inner())
}

/// Hands text over to the typing task.
struct LiveOutput(mpsc::UnboundedSender<String>);

#[async_trait::async_trait]
impl TextOutput for LiveOutput {
    async fn output(&self, text: &str) -> Result<(), OutputError> {
        self.0
            .send(text.to_string())
            .map_err(|_| nixy_wtype::unavailable("Live typing has ended"))
    }

    async fn is_available(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        "wtype"
    }
}

struct Typist {
    desktop: Arc<dyn Desktop>,
    /// What is not typed yet.
    text: String,
    /// The window that got the end of the last piece.
    window: Option<String>,
    status: Arc<Mutex<Status>>,
}

/// Why typing stopped before the end of the text.
enum Stop {
    /// A check said no. It may say yes later.
    Refused(OutputError),
    /// Trying again would not help, or could type something twice.
    Failed(OutputError),
}

impl Typist {
    async fn run(
        mut self,
        mut texts: mpsc::UnboundedReceiver<String>,
        mut finish: oneshot::Receiver<()>,
    ) -> Rest {
        let mut finishing = false;
        while !finishing {
            let waiting = matches!(*lock(&self.status), Status::Waiting { .. });
            tokio::select! {
                biased;
                Some(text) = texts.recv() => self.text += &text,
                _ = &mut finish => finishing = true,
                _ = tokio::time::sleep(RETRY), if waiting => {}
            }
            while let Ok(text) = texts.try_recv() {
                self.text += &text;
            }
            if *lock(&self.status) != Status::GaveUp {
                self.attempt().await;
            }
        }
        // Only the full stop of a sentence that is already typed: not worth
        // the clipboard.
        if self.text.is_empty() || (self.text == "." && self.window.is_some()) {
            return Rest::None;
        }
        match self.desktop.copy(&self.text).await {
            Ok(()) => Rest::Copied,
            Err(error) => Rest::Lost(error.to_string()),
        }
    }

    async fn attempt(&mut self) {
        let before = self.text.len();
        let stop = self.type_text().await;
        let progress = self.text.len() < before;
        let mut status = lock(&self.status);
        *status = match (stop, &*status) {
            (Ok(()), _) => Status::Typing,
            (Err(Stop::Failed(error)), _) => {
                tracing::warn!("Live typing stops: {error}");
                Status::GaveUp
            }
            (Err(Stop::Refused(error)), Status::Waiting { since, noticed, .. }) if !progress => {
                if since.elapsed() >= HOLD {
                    tracing::warn!("Live typing stops after waiting: {error}");
                    Status::GaveUp
                } else {
                    Status::Waiting {
                        since: *since,
                        reason: reason(&error),
                        noticed: *noticed,
                    }
                }
            }
            (Err(Stop::Refused(error)), _) => {
                tracing::debug!("Live typing waits: {error}");
                Status::Waiting {
                    since: Instant::now(),
                    reason: reason(&error),
                    noticed: false,
                }
            }
        };
    }

    /// Type the text, piece by piece, for as long as the checks allow it.
    async fn type_text(&mut self) -> Result<(), Stop> {
        nixy_wtype::validate_text(&self.text, None).map_err(Stop::Failed)?;
        let mut shortcuts = None;
        while !self.text.is_empty() {
            let window = self.desktop.ready_window().await.map_err(Stop::Refused)?;
            if self.window.as_ref().is_some_and(|last| *last != window) {
                self.text = for_new_window(&self.text).to_string();
                if self.text.is_empty() {
                    break;
                }
            }
            if shortcuts.is_none() {
                let guard = self.desktop.suppress_shortcuts().await;
                shortcuts = Some(guard.map_err(Stop::Refused)?);
            }
            let end = first_piece(&self.text).len();
            let piece: String = self.text.drain(..end).collect();
            self.window = Some(window);
            if let Err(error) = self.desktop.type_piece(&piece).await {
                // Unknown how much arrived. Copying it can not type it twice.
                self.text.insert_str(0, &piece);
                return Err(Stop::Failed(error));
            }
            // Typing takes about 0.2 s. If the focus moved in that time, the end
            // of the piece is in the new window, and the next piece continues it
            // there, space included. A move after this is one between pieces.
            if let Some(window) = self.desktop.focused_window().await {
                self.window = Some(window);
            }
        }
        Ok(())
    }
}

/// `text` without the full stop and space that join it to the sentence before,
/// which is in another window.
fn for_new_window(text: &str) -> &str {
    match text.strip_prefix('.') {
        Some(rest) if rest.is_empty() || rest.starts_with(' ') => rest.trim_start(),
        _ => text.trim_start(),
    }
}

/// The start of `text`, up to [`PIECE_CHARS`], ending before a space if it can.
fn first_piece(text: &str) -> &str {
    let Some((limit, _)) = text.char_indices().nth(PIECE_CHARS) else {
        return text;
    };
    if text[limit..].starts_with(' ') {
        return &text[..limit];
    }
    match text[..limit].rfind(' ') {
        Some(space) if space > 0 => &text[..space],
        _ => &text[..limit],
    }
}

/// The part of a refusal that a user can act on.
fn reason(error: &OutputError) -> String {
    match error {
        OutputError::InjectionFailed(text) => text.split(';').next().unwrap_or(text).to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A session that does as it is told and remembers what was done to it.
    #[derive(Default)]
    pub(crate) struct Fake {
        state: Mutex<FakeState>,
    }

    #[derive(Default)]
    struct FakeState {
        /// The focused window, or why it may not be typed into.
        window: Option<Result<&'static str, &'static str>>,
        /// What the window becomes while the piece with this number is typed.
        next: Option<(usize, Result<&'static str, &'static str>)>,
        /// What the window becomes right after the piece with this number.
        between: Option<(usize, Result<&'static str, &'static str>)>,
        fail_piece: Option<usize>,
        fail_copy: bool,
        piece_time: Duration,
        checks: usize,
        typed: Vec<(&'static str, String)>,
        copied: Vec<String>,
        guards: Arc<Mutex<(usize, usize)>>,
    }

    impl Fake {
        pub(crate) fn new(window: Result<&'static str, &'static str>) -> Arc<Self> {
            let fake = Self::default();
            fake.state().window = Some(window);
            Arc::new(fake)
        }

        fn state(&self) -> std::sync::MutexGuard<'_, FakeState> {
            self.state.lock().unwrap()
        }

        pub(crate) fn focus(&self, window: Result<&'static str, &'static str>) {
            self.state().window = Some(window);
        }

        /// Let wtype fail on the piece with this number.
        pub(crate) fn fail_piece(&self, number: usize) {
            self.state().fail_piece = Some(number);
        }

        /// Let there be no clipboard.
        pub(crate) fn fail_copy(&self) {
            self.state().fail_copy = true;
        }

        pub(crate) fn typed(&self) -> String {
            self.state()
                .typed
                .iter()
                .map(|(_, text)| text.as_str())
                .collect()
        }

        fn typed_in(&self, window: &str) -> String {
            self.state()
                .typed
                .iter()
                .filter(|(at, _)| *at == window)
                .map(|(_, text)| text.as_str())
                .collect()
        }

        pub(crate) fn copied(&self) -> Vec<String> {
            self.state().copied.clone()
        }

        /// How often shortcuts were turned off, and on again.
        fn guards(&self) -> (usize, usize) {
            *self.state().guards.lock().unwrap()
        }
    }

    struct FakeGuard(Arc<Mutex<(usize, usize)>>);

    impl Drop for FakeGuard {
        fn drop(&mut self) {
            self.0.lock().unwrap().1 += 1;
        }
    }

    #[async_trait::async_trait]
    impl Desktop for Fake {
        async fn ready_window(&self) -> Result<String, OutputError> {
            let mut state = self.state();
            state.checks += 1;
            state
                .window
                .unwrap()
                .map(str::to_string)
                .map_err(nixy_wtype::unavailable)
        }

        async fn focused_window(&self) -> Option<String> {
            let mut state = self.state();
            let window = state.window.unwrap().ok().map(str::to_string);
            if let Some((_, then)) = state.between.filter(|(at, _)| *at == state.typed.len()) {
                state.window = Some(then);
            }
            window
        }

        async fn suppress_shortcuts(&self) -> Result<Box<dyn Send>, OutputError> {
            let state = self.state();
            state.guards.lock().unwrap().0 += 1;
            Ok(Box::new(FakeGuard(state.guards.clone())))
        }

        async fn type_piece(&self, text: &str) -> Result<(), OutputError> {
            let time = {
                let mut state = self.state();
                let (off, on) = *state.guards.lock().unwrap();
                assert_eq!(off, on + 1, "typed with the shortcuts on");
                let window = state.window.unwrap().expect("typed into a refusal");
                state.typed.push((window, text.to_string()));
                let number = state.typed.len();
                if let Some((_, then)) = state.next.filter(|(at, _)| *at == number) {
                    state.window = Some(then);
                }
                if state.fail_piece == Some(number) {
                    return Err(nixy_wtype::unavailable("wtype failed"));
                }
                state.piece_time
            };
            tokio::time::sleep(time).await;
            Ok(())
        }

        async fn copy(&self, text: &str) -> Result<(), OutputError> {
            let mut state = self.state();
            if state.fail_copy {
                return Err(OutputError::AllMethodsFailed);
            }
            state.copied.push(text.to_string());
            Ok(())
        }
    }

    const LONG: &str = "This sentence is long enough to need more than two pieces of text to type.";

    /// Let the typing task do all it can do now.
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    #[test]
    fn pieces_end_before_a_space_and_lose_nothing() {
        for text in [
            LONG.to_string(),
            "short".to_string(),
            format!("{} b", "a".repeat(40)),
            "a".repeat(95),
            "日本語".repeat(30),
            format!(" {}", "ü".repeat(60)),
        ] {
            let (mut rest, mut pieces) = (text.as_str(), Vec::new());
            while !rest.is_empty() {
                let piece = first_piece(rest);
                assert!(!piece.is_empty() && piece.chars().count() <= PIECE_CHARS);
                pieces.push(piece);
                rest = &rest[piece.len()..];
            }
            assert_eq!(pieces.concat(), text);
        }
        assert_eq!(first_piece(LONG), "This sentence is long enough to need");
    }

    #[tokio::test(start_paused = true)]
    async fn a_sentence_is_typed_in_checked_pieces_with_shortcuts_off_once() {
        let fake = Fake::new(Ok("a"));
        let (live, output) = LiveTyping::on(fake.clone());
        output.output(LONG).await.unwrap();
        settle().await;
        assert_eq!(fake.typed(), LONG);
        assert_eq!(fake.state().typed.len(), 2);
        assert_eq!(fake.state().checks, 2);
        assert_eq!(fake.guards(), (1, 1));
        assert_eq!(live.finish().await, Rest::None);
        assert!(fake.copied().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_window_does_not_get_the_end_of_the_last_sentence() {
        for (next, want) in [
            (". Hello", "Hello"),
            (" Hello", "Hello"),
            (".", ""),
            (".5 percent", ".5 percent"),
        ] {
            let fake = Fake::new(Ok("a"));
            let (live, output) = LiveTyping::on(fake.clone());
            output.output("First").await.unwrap();
            settle().await;
            fake.focus(Ok("b"));
            output.output(next).await.unwrap();
            settle().await;
            assert_eq!(fake.typed_in("a"), "First");
            assert_eq!(fake.typed_in("b"), want);
            assert_eq!(live.finish().await, Rest::None);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_piece_cut_short_by_a_focus_change_is_not_typed_again() {
        let fake = Fake::new(Ok("a"));
        fake.state().next = Some((1, Ok("b")));
        let (live, output) = LiveTyping::on(fake.clone());
        output.output(LONG).await.unwrap();
        assert_eq!(live.finish().await, Rest::None);
        assert_eq!(fake.typed_in("a"), "This sentence is long enough to need");
        // The end of the first piece may be in the new window, so the space
        // between the two stays.
        assert_eq!(fake.typed_in("b"), " more than two pieces of text to type.");
        assert!(fake.copied().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_focus_change_between_pieces_starts_clean_in_the_new_window() {
        for (text, first, second) in [
            (
                LONG,
                "This sentence is long enough to need",
                "more than two pieces of text to type.",
            ),
            // A long word fills the piece, and the next sentence follows it.
            (
                "Aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa. Next one",
                "Aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "Next one",
            ),
        ] {
            let fake = Fake::new(Ok("a"));
            fake.state().between = Some((1, Ok("b")));
            let (live, output) = LiveTyping::on(fake.clone());
            output.output(text).await.unwrap();
            assert_eq!(live.finish().await, Rest::None);
            assert_eq!(fake.typed_in("a"), first);
            assert_eq!(fake.typed_in("b"), second);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn refused_text_waits_in_order_and_is_typed_when_the_reason_is_over() {
        let fake = Fake::new(Ok("a"));
        let (live, output) = LiveTyping::on(fake.clone());
        output.output("One").await.unwrap();
        settle().await;
        fake.focus(Err("Ctrl or Alt is held"));
        output.output(". Two").await.unwrap();
        output.output(".").await.unwrap();
        settle().await;
        assert_eq!(live.notice(), None);
        tokio::time::sleep(NOTICE_AFTER).await;
        assert_eq!(live.notice().as_deref(), Some("Ctrl or Alt is held"));
        assert_eq!(live.notice(), None, "told twice");
        output.output(" Three").await.unwrap();
        settle().await;
        assert_eq!(fake.typed(), "One");

        fake.focus(Ok("a"));
        tokio::time::sleep(RETRY * 2).await;
        assert_eq!(fake.typed(), "One. Two. Three");
        assert_eq!(live.finish().await, Rest::None);
        assert!(fake.copied().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn after_thirty_seconds_it_gives_up_and_the_end_copies_once() {
        let fake = Fake::new(Ok("a"));
        // The screen locks in the middle of the sentence.
        fake.state().next = Some((1, Err("The screen is locked")));
        let (live, output) = LiveTyping::on(fake.clone());
        output.output(LONG).await.unwrap();
        tokio::time::sleep(HOLD - RETRY * 2).await;
        assert!(!live.gave_up());
        tokio::time::sleep(RETRY * 4).await;
        assert!(live.gave_up());
        assert!(fake.copied().is_empty(), "copied before the end");

        // The dictation stops; the engine still sends its last words. The
        // window is fine again, but typing is over.
        fake.focus(Ok("a"));
        output.output(". The end").await.unwrap();
        settle().await;
        output.output(".").await.unwrap();
        assert_eq!(live.finish().await, Rest::Copied);
        assert_eq!(fake.typed(), "This sentence is long enough to need");
        assert_eq!(
            fake.copied(),
            [" more than two pieces of text to type.. The end."]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn typing_some_of_the_text_starts_the_wait_again() {
        let fake = Fake::new(Err("Ctrl or Alt is held"));
        let (live, output) = LiveTyping::on(fake.clone());
        output.output(LONG).await.unwrap();
        tokio::time::sleep(Duration::from_secs(20)).await;
        fake.state().next = Some((1, Err("Ctrl or Alt is held")));
        fake.focus(Ok("a"));
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert_eq!(fake.state().typed.len(), 1);
        assert!(!live.gave_up());
        live.cancel().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_copies_refused_text_at_once() {
        let fake = Fake::new(Err("The active window uses XWayland"));
        let (live, output) = LiveTyping::on(fake.clone());
        output.output("One").await.unwrap();
        output.output(".").await.unwrap();
        let start = Instant::now();
        assert_eq!(live.finish().await, Rest::Copied);
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(fake.copied(), ["One."]);
        assert_eq!(fake.typed(), "");
        assert!(output.output("late").await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn the_start_of_a_dictation_is_never_trimmed() {
        for window in [Ok("a"), Err("Ctrl or Alt is held")] {
            let fake = Fake::new(window);
            let (live, output) = LiveTyping::on(fake.clone());
            output.output(". Hello").await.unwrap();
            settle().await;
            live.finish().await;
            assert_eq!(fake.typed() + &fake.copied().concat(), ". Hello");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_last_full_stop_is_not_copied() {
        let fake = Fake::new(Ok("a"));
        let (live, output) = LiveTyping::on(fake.clone());
        output.output("Hello").await.unwrap();
        settle().await;
        fake.focus(Err("Ctrl or Alt is held"));
        output.output(".").await.unwrap();
        assert_eq!(live.finish().await, Rest::None);
        assert!(fake.copied().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_wtype_is_not_tried_again() {
        let fake = Fake::new(Ok("a"));
        fake.fail_piece(2);
        let (live, output) = LiveTyping::on(fake.clone());
        output.output(LONG).await.unwrap();
        settle().await;
        assert!(live.gave_up());
        tokio::time::sleep(HOLD).await;
        assert_eq!(fake.state().typed.len(), 2);
        assert_eq!(live.finish().await, Rest::Copied);
        assert_eq!(fake.copied(), [" more than two pieces of text to type."]);
        assert_eq!(fake.guards(), (1, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn text_that_would_press_a_key_is_never_typed() {
        let fake = Fake::new(Ok("a"));
        let (live, output) = LiveTyping::on(fake.clone());
        output.output("rm\n").await.unwrap();
        settle().await;
        assert!(live.gave_up());
        assert_eq!(live.finish().await, Rest::Copied);
        assert_eq!(fake.typed(), "");
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancel_stops_in_the_middle_and_copies_nothing() {
        for window in [Ok("a"), Err("The screen is locked")] {
            let fake = Fake::new(window);
            fake.state().piece_time = Duration::from_millis(200);
            let (live, output) = LiveTyping::on(fake.clone());
            output.output(LONG).await.unwrap();
            settle().await;
            live.cancel().await;
            let (off, on) = fake.guards();
            assert_eq!(off, on, "the shortcuts stayed off");
            tokio::time::sleep(HOLD * 2).await;
            assert!(fake.state().typed.len() <= 1);
            assert!(fake.copied().is_empty());
        }
    }
}

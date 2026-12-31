// Exercise the shipped library's output with deterministic transcripts.
// Nixy's package builds this and runs it against stand-ins for hyprctl, wtype
// and wl-copy (tests/voxtype/recovery.py in nixy-os).
// No microphone/model fixture can reliably spell an adversarial transcript.
//
//   nixy-output-probe CONFIG              stdin is one dictation
//   nixy-output-probe CONFIG live         each line of stdin is what a live
//                                         dictation hands over; it ends with
//                                         stdin, and what became of the text
//                                         that was not typed is printed
//   nixy-output-probe CONFIG live-cancel  the same, but cancelled at the end
use std::io::{BufRead, Read};
use std::time::Duration;
use voxtype::output::nixy_live::LiveTyping;
use voxtype::output::{create_output_chain, output_with_fallback, OutputOptions};

#[tokio::main]
async fn main() {
    let path = std::env::args().nth(1).expect("config path");
    let config = voxtype::config::load_config(Some(std::path::Path::new(&path))).unwrap();
    let mode = std::env::args().nth(2);
    if mode.is_some() {
        let (live, output) = LiveTyping::start(
            config.output.effective_pre_type_delay_ms(),
            config.output.type_delay_ms,
        );
        let (lines, mut segments) = tokio::sync::mpsc::unbounded_channel();
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let _ = lines.send(line.unwrap());
            }
        });
        while let Some(segment) = segments.recv().await {
            output.output(&segment).await.unwrap();
        }
        if mode.as_deref() == Some("live-cancel") {
            live.cancel().await;
        } else {
            println!("gave up: {}", live.gave_up());
            println!("rest: {:?}", live.finish().await);
        }
        return;
    }
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text).unwrap();
    output_with_fallback(
        &create_output_chain(&config.output),
        &text,
        OutputOptions {
            history_context: None,
            pre_output_command: None,
            post_output_command: None,
            wait_for_modifier_release: false,
            modifier_release_timeout: Duration::from_secs(1),
        },
    )
    .await
    .unwrap();
}

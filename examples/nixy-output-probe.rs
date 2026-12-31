// Exercise the shipped library's output chain with deterministic transcripts.
// Nixy's package builds this and runs it against stand-ins for hyprctl, wtype
// and wl-copy (tests/voxtype/recovery.py in nixy-os).
// No microphone/model fixture can reliably spell an adversarial transcript.
use std::io::Read;
use std::time::Duration;
use voxtype::output::{create_output_chain, output_with_fallback, OutputOptions};

#[tokio::main]
async fn main() {
    let path = std::env::args().nth(1).expect("config path");
    let config = voxtype::config::load_config(Some(std::path::Path::new(&path))).unwrap();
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

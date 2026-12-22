//! `wingspan-devserver fake-thetadata`, as the process a person runs: the real
//! binary, a real socket, a real HTTP client. The unit tests beside `main`
//! cover the flags; this covers that the thing actually serves.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

/// A child that is killed when the test ends, passing or not.
struct Terminal {
    child: Child,
    base_url: String,
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Start the binary on a free port (`--port 0`) and read the URL off its
/// one-line banner.
fn start(extra: &[&str]) -> (Terminal, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_wingspan-devserver"))
        .arg("fake-thetadata")
        .args(["--port", "0"])
        .args(extra)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("the devserver binary starts");
    let mut banner = String::new();
    BufReader::new(child.stdout.take().expect("piped stdout"))
        .read_line(&mut banner)
        .expect("a banner line");
    let base_url = banner
        .split_whitespace()
        .find(|word| word.starts_with("http://"))
        .unwrap_or_else(|| panic!("no URL in the banner: {banner:?}"))
        .to_string();
    (Terminal { child, base_url }, banner)
}

#[tokio::test]
async fn the_binary_serves_a_fake_terminal_on_the_port_it_prints() {
    let (terminal, banner) = start(&[]);
    assert!(
        banner.starts_with("fake Theta Terminal on http://127.0.0.1:")
            && banner.contains("/v3 (options standard, indices standard, stocks value)")
            && banner.contains("set [thetadata] base_url to it; Ctrl-C stops it"),
        "{banner}"
    );

    let status = reqwest::get(format!("{}/terminal/mdds/status", terminal.base_url))
        .await
        .expect("the terminal answers")
        .text()
        .await
        .expect("a body");
    assert_eq!(status.trim(), "CONNECTED");

    // It speaks the documented wire: an SPX level, as JSON, on the real clock.
    let spot: serde_json::Value = reqwest::get(format!(
        "{}/index/snapshot/price?symbol=SPX&format=json",
        terminal.base_url
    ))
    .await
    .expect("the terminal answers")
    .json()
    .await
    .expect("JSON");
    assert!(
        spot["response"][0]["price"]
            .as_f64()
            .is_some_and(|p| p > 0.0),
        "{spot}"
    );
}

#[tokio::test]
async fn the_tier_flags_reach_the_terminal() {
    let (terminal, banner) = start(&["--indices-tier", "none", "--mdds", "unverified"]);
    assert!(banner.contains("indices none"), "{banner}");

    let status = reqwest::get(format!("{}/terminal/mdds/status", terminal.base_url))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(status.trim(), "UNVERIFIED");

    // Not connected: data endpoints are a 474, whatever the tier says.
    let response = reqwest::get(format!(
        "{}/index/snapshot/price?symbol=SPX&format=json",
        terminal.base_url
    ))
    .await
    .unwrap();
    assert_eq!(response.status().as_u16(), 474);
}

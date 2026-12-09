//! Put text on the system clipboard: through the desktop's own tool when there is one,
//! else through the terminal (OSC 52), which also reaches the local clipboard over ssh.

use std::io::{self, Write};
use std::process::{Command, Stdio};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;

/// How the text got to the clipboard.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Via {
    /// A clipboard tool took it: it is there for sure.
    Tool,
    /// The terminal was asked to take it; a terminal that can't ignores the request.
    Terminal,
}

pub fn copy(text: &str) -> io::Result<Via> {
    // Over ssh the tools would fill the clipboard of the far machine.
    let remote = std::env::var_os("SSH_CONNECTION").is_some();
    if !remote && tools().iter().any(|t| pipe_to(t, text)) {
        return Ok(Via::Tool);
    }
    let mut out = io::stdout().lock();
    out.write_all(osc52(text).as_bytes())?;
    out.flush()?;
    Ok(Via::Terminal)
}

/// The clipboard tools worth a try here, best first.
fn tools() -> Vec<&'static [&'static str]> {
    let mut tools: Vec<&[&str]> = Vec::new();
    if cfg!(target_os = "macos") {
        tools.push(&["pbcopy"]);
    } else {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            tools.push(&["wl-copy"]);
        }
        if std::env::var_os("DISPLAY").is_some() {
            tools.push(&["xclip", "-selection", "clipboard"]);
            tools.push(&["xsel", "--clipboard", "--input"]);
        }
    }
    tools
}

/// Feed `text` to a tool that reads the clipboard's new content from its input.
fn pipe_to(argv: &[&str], text: &str) -> bool {
    let Ok(mut child) = Command::new(argv[0])
        .args(&argv[1..])
        .stdin(Stdio::piped())
        // The tools stay around to serve the clipboard: they must not hold the terminal.
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let wrote = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
    child.wait().is_ok_and(|status| status.success()) && wrote
}

/// The escape sequence that asks the terminal to set the clipboard.
fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", B64.encode(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc52_carries_the_text_as_base64() {
        assert_eq!(osc52("hi"), "\x1b]52;c;aGk=\x07");
    }
}

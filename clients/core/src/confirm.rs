//! `confirm.request`: the brain's question before a line the safety gate wants
//! the user to approve — for example `press return` when the focused element
//! is unknown, so Return could send, delete or pay. The macOS app shows a
//! countdown pill (Cancel / Now). A headless client cannot ask, so it answers
//! no; in a terminal the question is printed on stderr and the answer read
//! from stdin: Enter alone, any other answer and no answer in time are no.

use std::io::{BufRead, IsTerminal, Write};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

/// Reads answers to `confirm.request` from the terminal. `lines` is None
/// when stdin is not a terminal: no one can answer, every confirmation is no.
pub struct Confirmer {
    lines: Option<Receiver<String>>,
}

impl Confirmer {
    /// A reader on stdin when it is a terminal. A thread collects the lines
    /// (they arrive while the wait for an answer is on), and nothing is read
    /// before the first question.
    pub fn terminal() -> Confirmer {
        if !std::io::stdin().is_terminal() {
            return Confirmer { lines: None };
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut input = std::io::stdin().lock();
            let mut line = String::new();
            loop {
                line.clear();
                match input.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(line.trim().to_string()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Confirmer { lines: Some(rx) }
    }

    /// True when a terminal can answer (the question then goes to stderr).
    pub fn available(&self) -> bool {
        self.lines.is_some()
    }

    /// Ask about `summary` (for example `press return (the focused element is
    /// unknown)`) and wait at most `countdown_s` for the answer — the brain's
    /// own wait is 60 s. Only `y` or `yes` allows the line; Enter alone, any
    /// other answer and a timeout are no.
    pub fn ask(&self, summary: &str, countdown_s: f64) -> bool {
        let Some(lines) = &self.lines else {
            return false;
        };
        eprint!("allow {summary}? [y/N] ");
        let _ = std::io::stderr().flush();
        let wait = Duration::from_secs_f64(countdown_s.clamp(1.0, 60.0));
        match lines.recv_timeout(wait) {
            Ok(answer) if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") => true,
            Ok(_) => {
                eprintln!("not allowed");
                false
            }
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => {
                eprintln!("no answer: not allowed");
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_a_terminal_every_confirmation_is_no() {
        let c = Confirmer { lines: None };
        assert!(!c.available());
        assert!(!c.ask("press return (the focused element is unknown)", 60.0));
    }

    #[test]
    fn only_yes_is_a_yes_and_a_timeout_is_no() {
        let (tx, rx) = std::sync::mpsc::channel();
        let c = Confirmer { lines: Some(rx) };
        tx.send("y".into()).unwrap();
        assert!(c.ask("press return", 5.0));
        tx.send("yes".into()).unwrap();
        assert!(c.ask("press return", 5.0));
        for answer in ["", "n", "no", "yep", "maybe"] {
            tx.send(answer.into()).unwrap();
            assert!(!c.ask("press return", 5.0), "{answer:?} is not a yes");
        }
        // No answer in the countdown: no.
        assert!(!c.ask("press return", 1.0));
    }
}

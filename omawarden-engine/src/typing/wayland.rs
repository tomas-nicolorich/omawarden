use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::provider::TypingProvider;

/// Some inputs drop characters when keys arrive without a pause.
const KEY_DELAY_MS: &str = "12";

/// Longest part typed by one `wtype` process, so that one part takes under a
/// second: locking the vault waits for the part being typed.
const MAX_PART_CHARS: usize = 64;

/// `wtype` gives each new character the next raw key number, starting at 1.
/// Chromium acts on some raw numbers whatever character they carry: 14 is
/// Backspace, and 1 is Escape, which closes a suggestion list and loses the
/// character. `-p Shift_L` takes number 1, which leaves 2 to 13. It releases a
/// key that was never pressed, so it has no other effect.
const MAX_PART_DIFFERENT_CHARS: usize = 12;

const TIMEOUT: Duration = Duration::from_secs(3);

/// Wayland typing provider backed by `wtype`.
#[derive(Debug, Clone)]
pub struct WtypeProvider {
    path: PathBuf,
}

impl Default for WtypeProvider {
    fn default() -> Self {
        let path = std::env::var_os("OMA_WTYPE_PATH").unwrap_or_else(|| "wtype".into());
        Self::new(Path::new(&path))
    }
}

impl WtypeProvider {
    pub fn new(path: &Path) -> Self {
        Self {
            path: which::which(path).unwrap_or_else(|_| path.to_path_buf()),
        }
    }

    fn run(&self, args: &[&str], input: &str) -> io::Result<()> {
        let mut child = Command::new(&self.path)
            .args(args)
            // wtype decodes its input with the locale's character set.
            .env("LC_ALL", "C.UTF-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        // A part always fits in the pipe buffer, so this can't block.
        let written = child
            .stdin
            .take()
            .expect("stdin was piped")
            .write_all(input.as_bytes());
        let deadline = Instant::now() + TIMEOUT;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "wtype did not finish in time",
                ));
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        written?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other("wtype failed"))
        }
    }
}

impl TypingProvider for WtypeProvider {
    fn name(&self) -> &'static str {
        "wayland"
    }

    fn unavailable_reason(&self) -> Option<String> {
        which::which(&self.path).is_err().then(|| {
            "Wayland typing utility 'wtype' not found. Please install 'wtype'.".to_string()
        })
    }

    fn split_text<'a>(&self, text: &'a str) -> Vec<&'a str> {
        let mut parts = Vec::new();
        let mut start = 0;
        let mut length = 0;
        let mut seen = Vec::with_capacity(MAX_PART_DIFFERENT_CHARS);
        for (index, character) in text.char_indices() {
            let new = !seen.contains(&character);
            if length == MAX_PART_CHARS || (new && seen.len() == MAX_PART_DIFFERENT_CHARS) {
                parts.push(&text[start..index]);
                start = index;
                length = 0;
                seen.clear();
            }
            if !seen.contains(&character) {
                seen.push(character);
            }
            length += 1;
        }
        if start < text.len() {
            parts.push(&text[start..]);
        }
        parts
    }

    fn type_text(&self, part: &str) -> io::Result<()> {
        // `wtype` numbers the keys in its arguments before it reads the text,
        // but sends keys in order. `-p` must come after the text: Hyprland
        // gives an input method (fcitx5) the keymap only at the first key, and
        // before the text is read that keymap has no entry for it.
        self.run(&["-d", KEY_DELAY_MS, "-", "-p", "Shift_L"], part)
    }

    fn press_key(&self, key: &str) -> io::Result<()> {
        // The keymap is complete from the start here, because no text is read.
        self.run(&["-p", "Shift_L", "-k", key], "")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(text: &str) -> Vec<&str> {
        WtypeProvider::new(Path::new("wtype")).split_text(text)
    }

    #[test]
    fn splits_only_when_a_part_has_too_many_different_characters() {
        assert_eq!(split(""), Vec::<&str>::new());
        assert_eq!(split("abcabcabc"), ["abcabcabc"]);
        assert_eq!(split("abcdefghijkl"), ["abcdefghijkl"]);
        assert_eq!(split("abcdefghijklaaa"), ["abcdefghijklaaa"]);
        assert_eq!(split("abcdefghijklm"), ["abcdefghijkl", "m"]);
        assert_eq!(split("ñandú-çédille-ß€x"), ["ñandú-çédille-ß", "€x"]);
    }

    #[test]
    fn splits_long_text_and_loses_nothing() {
        assert_eq!(split(&"a".repeat(65)), ["a".repeat(64), "a".into()]);
        let ascii: String = (' '..='~').collect();
        for text in [ascii.repeat(3), "é€𝄞ß".repeat(40)] {
            let parts = split(&text);
            assert_eq!(parts.concat(), text);
            for part in parts {
                let different: std::collections::HashSet<char> = part.chars().collect();
                assert!(part.chars().count() <= MAX_PART_CHARS);
                assert!(different.len() <= MAX_PART_DIFFERENT_CHARS);
            }
        }
    }
}

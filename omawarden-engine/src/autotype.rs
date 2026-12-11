//! Autotype: types a login into the focused window, following a sequence of
//! steps from `autotype.json`.

use serde::Deserialize;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;
use zeroize::Zeroizing;

use crate::clipboard::ClipboardScope;
use crate::config::{Config, ConfigManager};
use crate::typing::TypingProvider;
use crate::vault::{resolve_copy_field, CopyFieldSelector, VaultItem, VaultOutputItem};

/// Kept apart from `config.json`: an engine that doesn't know these settings
/// would drop them when it rewrites that file.
pub const AUTOTYPE_FILENAME: &str = "autotype.json";

const MAX_STEPS: usize = 32;
const MAX_WAIT_MS: u64 = 10_000;

/// Gives the page time to react before the next step.
const STEP_PAUSE: Duration = Duration::from_millis(100);

const KEYS: [&str; 12] = [
    "Tab",
    "Return",
    "Escape",
    "space",
    "BackSpace",
    "Delete",
    "Up",
    "Down",
    "Left",
    "Right",
    "Home",
    "End",
];

// The variants without data have braces so that serde rejects unknown fields.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum Step {
    Username {},
    Password {},
    Totp {},
    Key { value: String },
    Wait { ms: u64 },
}

impl Step {
    /// The vault field that this step types, if any.
    fn field(&self) -> Option<CopyFieldSelector<'static>> {
        match self {
            Self::Username {} => Some(CopyFieldSelector::Username),
            Self::Password {} => Some(CopyFieldSelector::Password),
            Self::Totp {} => Some(CopyFieldSelector::Totp),
            Self::Key { .. } | Self::Wait { .. } => None,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sequences {
    default: Option<Vec<Step>>,
    #[serde(default)]
    items: HashMap<String, Vec<Step>>,
}

impl Sequences {
    /// A missing file means the built-in sequence. Any other problem is an
    /// error, because a fallback could type into the wrong field.
    fn load(path: &Path) -> Result<Self, String> {
        let explain = |error: String| format!("Invalid {}: {error}", path.display());
        let content = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(explain(error.to_string())),
        };
        let sequences: Self =
            serde_json::from_str(&content).map_err(|error| explain(error.to_string()))?;
        if let Some(steps) = &sequences.default {
            validate(steps).map_err(|error| explain(format!("default sequence: {error}")))?;
        }
        for (id, steps) in &sequences.items {
            validate(steps).map_err(|error| explain(format!("sequence for '{id}': {error}")))?;
        }
        Ok(sequences)
    }

    fn for_item(mut self, id: &str) -> Vec<Step> {
        self.items.remove(id).or(self.default).unwrap_or_else(|| {
            vec![
                Step::Username {},
                Step::Key {
                    value: "Tab".into(),
                },
                Step::Password {},
                Step::Key {
                    value: "Return".into(),
                },
            ]
        })
    }
}

fn validate(steps: &[Step]) -> Result<(), String> {
    if steps.is_empty() || steps.len() > MAX_STEPS {
        return Err(format!("must have 1 to {MAX_STEPS} steps"));
    }
    for step in steps {
        match step {
            Step::Key { value } if !KEYS.contains(&value.as_str()) => {
                return Err(format!(
                    "unknown key {value:?}. Use one of: {}",
                    KEYS.join(", ")
                ));
            }
            Step::Wait { ms } if *ms > MAX_WAIT_MS => {
                return Err(format!("a wait can't be longer than {MAX_WAIT_MS} ms"));
            }
            _ => {}
        }
    }
    Ok(())
}

/// What to type, and when.
pub struct AutotypeRequest<'a> {
    /// Exact ID of a login. Names are not accepted.
    pub id: &'a str,
    /// Wait before the first key, so the target window can get the focus.
    pub delay: Duration,
    /// Refuse to type if the vault session is no longer this one.
    pub expected_lock_generation: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct AutotypeError {
    pub message: String,
    /// True if some keys may have reached the window before the failure.
    pub typed: bool,
}

impl AutotypeError {
    fn untouched(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            typed: false,
        }
    }
}

/// The sequence file that belongs to a configuration.
fn sequences_path(config: &ConfigManager) -> PathBuf {
    config.config_path.with_file_name(AUTOTYPE_FILENAME)
}

/// Types a login into the focused window and returns the name of the login.
///
/// # Errors
/// Every check runs before the first key. After that, any error stops the
/// sequence, so a failed field is never followed by `Return`.
pub fn autotype(
    request: &AutotypeRequest<'_>,
    cfg: &Config,
    config: &ConfigManager,
    provider: &dyn TypingProvider,
) -> Result<String, AutotypeError> {
    if let Some(reason) = provider.unavailable_reason() {
        return Err(AutotypeError::untouched(reason));
    }
    let steps = Sequences::load(&sequences_path(config))
        .map_err(AutotypeError::untouched)?
        .for_item(request.id);
    let (item, generation) = unlocked_login(cfg, request.id).map_err(AutotypeError::untouched)?;
    if request
        .expected_lock_generation
        .is_some_and(|expected| expected != generation)
    {
        return Err(AutotypeError::untouched(
            "Vault session changed. Unlock the vault and try again.",
        ));
    }
    for selector in steps.iter().filter_map(Step::field) {
        field_text(&item, selector).map_err(AutotypeError::untouched)?;
    }

    std::thread::sleep(request.delay);
    run_steps(&steps, &item, provider, || {
        crate::daemon::guard_session_output(generation)
    })?;
    Ok(item.name)
}

/// Reads a login from the unlocked daemon. Unlike `copy`, this never falls
/// back to the offline cache, which needs the master password.
fn unlocked_login(cfg: &Config, id: &str) -> Result<(VaultItem, u64), String> {
    let locked = || "The vault is locked. Unlock it and try again.".to_string();
    crate::daemon::send_daemon_request(&serde_json::json!({ "action": "status" }))
        .filter(|reply| reply["is_unlocked"] == true)
        .ok_or_else(locked)?;
    // The lookup also matches names, so compare the ID of what it returns.
    let found = crate::vault::vault_output_item(cfg, id, true, || None)?
        .filter(|found| found.item.id == id && found.item.deleted_at.is_none())
        .ok_or_else(|| format!("Item '{id}' not found in vault"))?;
    let VaultOutputItem {
        item,
        scope: Some(ClipboardScope::Session(generation)),
    } = found
    else {
        return Err(locked());
    };
    if item.type_name != "login" {
        return Err(format!("Item '{}' is not a login", item.name));
    }
    Ok((item, generation))
}

fn field_text(
    item: &VaultItem,
    selector: CopyFieldSelector<'_>,
) -> Result<Zeroizing<String>, String> {
    let field = resolve_copy_field(item, selector)?;
    let text = Zeroizing::new(field.value);
    // A line break would press Return, and a tab would change the field.
    if text.chars().any(char::is_control) {
        return Err(format!(
            "Field '{}' of item '{}' has a control character and can't be typed",
            field.field_name, item.name
        ));
    }
    Ok(text)
}

/// Runs the steps, calling `authorize` before each group of keystrokes.
///
/// The value that `authorize` returns is held only while those keystrokes are
/// sent: locking the vault waits for it.
fn run_steps<G>(
    steps: &[Step],
    item: &VaultItem,
    provider: &dyn TypingProvider,
    authorize: impl Fn() -> io::Result<G>,
) -> Result<(), AutotypeError> {
    let mut typed = false;
    let mut send = |output: &dyn Fn() -> io::Result<()>| {
        let failed = |error: io::Error, typed| AutotypeError {
            message: error.to_string(),
            typed,
        };
        let _session = authorize().map_err(|error| failed(error, typed))?;
        typed = true;
        output().map_err(|error| failed(error, true))
    };
    for (index, step) in steps.iter().enumerate() {
        if index > 0 {
            std::thread::sleep(STEP_PAUSE);
        }
        match step {
            Step::Wait { ms } => std::thread::sleep(Duration::from_millis(*ms)),
            Step::Key { value } => send(&|| provider.press_key(value))?,
            Step::Username {} | Step::Password {} | Step::Totp {} => {
                let selector = step.field().expect("the step types a field");
                // Resolved here and not earlier, so an authenticator code is
                // current when it is typed.
                let text = field_text(item, selector).map_err(|message| AutotypeError {
                    message,
                    typed: index > 0,
                })?;
                for part in provider.split_text(&text) {
                    send(&|| provider.type_text(part))?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::typing::MockTypingProvider;
    use serde_json::json;
    use std::cell::Cell;

    fn login() -> VaultItem {
        serde_json::from_value(json!({
            "id": "fixture", "name": "Fixture", "type": 1, "type_name": "login",
            "sub_title": "", "search_text": "", "favorite": false,
            "login": {"username": "someone", "password": "fake-password"}
        }))
        .unwrap()
    }

    fn load(content: &str) -> Result<Sequences, String> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(AUTOTYPE_FILENAME);
        std::fs::write(&path, content).unwrap();
        Sequences::load(&path)
    }

    #[test]
    fn a_missing_file_gives_the_built_in_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let steps = Sequences::load(&dir.path().join(AUTOTYPE_FILENAME))
            .unwrap()
            .for_item("fixture");
        let provider = MockTypingProvider::new();
        run_steps(&steps, &login(), &provider, || Ok(())).unwrap();
        assert_eq!(provider.typed(), "someone<Tab>fake-password<Return>");
    }

    #[test]
    fn accepts_every_documented_step() {
        let sequences = load(
            r#"{"items": {"a": [
                {"type": "username"}, {"type": "password"}, {"type": "totp"},
                {"type": "key", "value": "space"}, {"type": "wait", "ms": 10000}
            ]}}"#,
        )
        .unwrap();
        assert_eq!(sequences.for_item("a").len(), 5);
    }

    #[test]
    fn errors_name_the_file_and_the_entry() {
        let error = load(r#"{"items": {"a": [{"type": "key", "value": "F1"}]}}"#).unwrap_err();
        assert!(error.contains(AUTOTYPE_FILENAME), "{error}");
        assert!(error.contains("'a'") && error.contains("F1"), "{error}");
        assert!(load("{").unwrap_err().contains(AUTOTYPE_FILENAME));
    }

    #[test]
    fn a_session_change_stops_before_the_next_keystrokes() {
        for (checks, expected) in [(0, ""), (1, "someone"), (2, "someone<Tab>")] {
            let provider = MockTypingProvider::new();
            let left = Cell::new(checks);
            let error = run_steps(
                &Sequences::default().for_item(""),
                &login(),
                &provider,
                || {
                    if left.get() == 0 {
                        return Err(io::Error::other("locked"));
                    }
                    left.set(left.get() - 1);
                    Ok(())
                },
            )
            .unwrap_err();
            assert_eq!(provider.typed(), expected);
            assert_eq!(
                error,
                AutotypeError {
                    message: "locked".into(),
                    typed: checks > 0
                }
            );
        }
    }
}

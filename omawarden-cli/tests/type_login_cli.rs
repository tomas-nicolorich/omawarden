#![cfg(target_os = "linux")]

use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const ID: &str = "aaaaaaaa-0000-4000-8000-000000000001";
const USERNAME: &str = "someone.long@example.test";
// More different characters than one wtype run may carry.
const PASSWORD: &str = "fake-Pass.word_0123456789!";

// Logs one line per run: the arguments, a tab, and the text read from stdin.
const WTYPE: &str = r#"#!/bin/sh
text=
case " $* " in *" - "*) text=$(cat);; esac
printf '%s\t%s\n' "$*" "$text" >> "$XDG_RUNTIME_DIR/wtype.log"
"#;

fn login() -> Value {
    json!({
        "id": ID, "name": "Fixture", "type": 1, "type_name": "login",
        "sub_title": "", "search_text": "", "favorite": false,
        "login": {"username": USERNAME, "password": PASSWORD, "totp": "JBSWY3DPEHPK3PXP"}
    })
}

fn write_script(path: &Path, content: &str) {
    // Written from a child process, so no other test can inherit the open
    // file and make running the script fail with ETXTBSY.
    let mut child = Command::new("sh")
        .args(["-c", r#"cat > "$1" && chmod 755 "$1""#, "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(content.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
}

/// A desktop with a fake daemon and a fake wtype.
struct Desk {
    dir: TempDir,
    stop: Arc<AtomicBool>,
    daemon: Option<thread::JoinHandle<()>>,
}

impl Desk {
    fn new(item: Value) -> Self {
        Self::with_daemon(item, true, usize::MAX)
    }

    /// The vault session changes after `checks` successful session checks.
    fn with_daemon(item: Value, unlocked: bool, checks: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        write_script(&dir.path().join("wtype"), WTYPE);
        let socket = dir.path().join("omawarden.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let checked = AtomicUsize::new(0);
        let daemon = thread::spawn(move || {
            for stream in listener.incoming() {
                if stopped.load(Ordering::SeqCst) {
                    break;
                }
                let mut stream = stream.unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                let Ok(request) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let reply = match request["action"].as_str().unwrap_or_default() {
                    "ping" => {
                        json!({"ok":true,"commit":omawarden_engine::GIT_HASH,"unlocked":unlocked})
                    }
                    "status" => json!({"ok":true,"is_unlocked":unlocked}),
                    "get_item" => json!({"ok":true,"lock_generation":41,"item":item}),
                    "output_generation" => {
                        let current = checked.fetch_add(1, Ordering::SeqCst) < checks;
                        json!({
                            "lock_generation": if current { 41 } else { 42 },
                            "credential_id":"11111111111111111111111111111111"
                        })
                    }
                    _ => json!({"ok":false,"error":"Unsupported fixture action"}),
                };
                let _ = writeln!(stream, "{reply}");
            }
        });
        Self {
            dir,
            stop,
            daemon: Some(daemon),
        }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn sequences(&self, value: Value) {
        fs::write(self.path().join("autotype.json"), value.to_string()).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        let dir = self.path();
        Command::new(env!("CARGO_BIN_EXE_omawarden"))
            .env_clear()
            .env("XDG_RUNTIME_DIR", dir)
            .env("OMAWARDEN_CONFIG_DIR", dir)
            .env("OMAWARDEN_DATA_DIR", dir)
            .env("HOME", dir)
            .env("WAYLAND_DISPLAY", "fixture-wayland")
            .env("OMA_WTYPE_PATH", dir.join("wtype"))
            .env("OMA_KEYRING_PROVIDER", "mock")
            .env("OMA_DAEMON_LAUNCH_STRATEGY", "disabled")
            .env("PATH", "/usr/bin:/bin")
            .args(["type", "--delay-ms", "0"])
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    /// The arguments and the text of each wtype run.
    fn runs(&self) -> Vec<(String, String)> {
        fs::read_to_string(self.path().join("wtype.log"))
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let (args, text) = line.split_once('\t').unwrap();
                (args.to_string(), text.to_string())
            })
            .collect()
    }

    /// Everything typed, with named keys in angle brackets.
    fn typed(&self) -> String {
        self.runs()
            .into_iter()
            .map(|(args, text)| match args.rsplit_once("-k ") {
                Some((_, key)) => format!("<{key}>"),
                None => text,
            })
            .collect()
    }

    #[track_caller]
    fn assert_refused(&self, args: &[&str], reason: &str) {
        let output = self.run(args);
        let reply = reply(&output);
        assert!(!output.status.success(), "{reply}");
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["typed"], false);
        let error = reply["error"].as_str().unwrap();
        assert!(error.contains(reason), "{error}");
        assert_eq!(self.runs(), [], "nothing may be typed");
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(self.path().join("omawarden.sock"));
        let daemon = self.daemon.take().unwrap().join();
        if !thread::panicking() {
            daemon.unwrap();
        }
    }
}

#[track_caller]
fn reply(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "{error}: {:?} {:?}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

#[test]
fn types_username_tab_password_return_by_default() {
    let desk = Desk::new(login());
    let output = desk.run(&[ID]);
    assert!(output.status.success(), "{}", reply(&output));
    assert_eq!(reply(&output), json!({"ok": true, "name": "Fixture"}));
    assert_eq!(desk.typed(), format!("{USERNAME}<Tab>{PASSWORD}<Return>"));
}

#[test]
fn secrets_stay_out_of_arguments_and_every_run_avoids_the_escape_and_backspace_keys() {
    let desk = Desk::new(login());
    assert!(desk.run(&[ID]).status.success());
    for (args, text) in desk.runs() {
        assert!(
            [
                // Shift_L must come after the text: see wayland.rs.
                "-d 12 - -p Shift_L",
                "-p Shift_L -k Tab",
                "-p Shift_L -k Return"
            ]
            .contains(&args.as_str()),
            "{args}"
        );
        let different: std::collections::HashSet<char> = text.chars().collect();
        assert!(different.len() <= 12, "{text}");
    }
}

#[test]
fn the_entry_sequence_wins_over_the_default_one() {
    let desk = Desk::new(login());
    desk.sequences(json!({"default": [{"type":"password"}]}));
    assert!(desk.run(&[ID]).status.success());
    assert_eq!(desk.typed(), PASSWORD);

    let desk = Desk::new(login());
    desk.sequences(json!({
        "default": [{"type":"password"}],
        "items": {ID: [{"type":"username"}, {"type":"wait","ms":1}, {"type":"key","value":"Return"}]}
    }));
    assert!(desk.run(&[ID]).status.success());
    assert_eq!(desk.typed(), format!("{USERNAME}<Return>"));
}

#[test]
fn types_a_current_authenticator_code() {
    let desk = Desk::new(login());
    desk.sequences(json!({"default": [{"type":"totp"}]}));
    let output = desk.run(&[ID]);
    assert!(output.status.success());
    let code = desk.typed();
    assert_eq!(code.len(), 6, "{code}");
    assert!(code.bytes().all(|byte| byte.is_ascii_digit()), "{code}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains(&code));
}

#[test]
fn an_invalid_sequence_file_types_nothing() {
    for sequences in [
        json!({"default": []}),
        json!({"default": [{"type":"text","value":"hello"}]}),
        json!({"default": [{"type":"password","value":"hello"}]}),
        json!({"default": [{"type":"key","value":"-M"}]}),
        json!({"default": [{"type":"wait","ms":10001}]}),
        json!({"default": vec![json!({"type":"password"}); 33]}),
        json!({"default": [{"type":"password"}], "unknown": 1}),
        json!({"items": {"another-entry": []}}),
        json!("not an object"),
    ] {
        let desk = Desk::new(login());
        desk.sequences(sequences);
        desk.assert_refused(&[ID], "autotype.json");
    }
}

#[test]
fn a_locked_vault_types_nothing() {
    Desk::with_daemon(login(), false, usize::MAX).assert_refused(&[ID], "locked");
}

#[test]
fn a_session_other_than_the_expected_one_types_nothing() {
    let desk = Desk::new(login());
    desk.assert_refused(&[ID, "--expected-lock-generation", "40"], "session changed");
    assert!(desk
        .run(&[ID, "--expected-lock-generation", "41"])
        .status
        .success());
}

#[test]
fn a_lock_before_the_first_key_types_nothing() {
    Desk::with_daemon(login(), true, 0).assert_refused(&[ID], "session changed");
}

#[test]
fn a_lock_halfway_stops_the_sequence() {
    // Enough checks for the username and Tab, but not for the password.
    let desk = Desk::new(login());
    assert!(desk.run(&[ID]).status.success());
    let before_password = desk
        .runs()
        .iter()
        .position(|(args, _)| args.ends_with("-k Tab"))
        .unwrap()
        + 1;

    let desk = Desk::with_daemon(login(), true, before_password);
    let output = desk.run(&[ID]);
    assert!(!output.status.success());
    assert_eq!(reply(&output)["typed"], true);
    assert_eq!(desk.typed(), format!("{USERNAME}<Tab>"));
}

#[test]
fn a_name_or_part_of_it_is_not_an_id() {
    Desk::new(login()).assert_refused(&["Fixture"], "not found");
}

#[test]
fn an_unsuitable_entry_types_nothing() {
    let mut card = login();
    card["type"] = json!(3);
    card["type_name"] = json!("card");
    Desk::new(card).assert_refused(&[ID], "not a login");

    let mut no_username = login();
    no_username["login"]["username"] = json!("");
    Desk::new(no_username).assert_refused(&[ID], "username");

    let mut no_password = login();
    no_password["login"]["password"] = Value::Null;
    Desk::new(no_password).assert_refused(&[ID], "password");

    let mut line_break = login();
    line_break["login"]["password"] = json!("fake\npassword");
    Desk::new(line_break).assert_refused(&[ID], "control character");

    let mut hidden = login();
    hidden["organization_id"] = json!("org");
    hidden["view_password"] = json!(false);
    Desk::new(hidden).assert_refused(&[ID], "");
}

#[test]
fn a_failed_password_is_not_followed_by_return() {
    let desk = Desk::new(login());
    write_script(
        &desk.path().join("wtype"),
        &WTYPE.replace(
            "printf",
            r#"case "$text" in fake*) exit 1;; esac
printf"#,
        ),
    );
    let output = desk.run(&[ID]);
    assert!(!output.status.success());
    assert_eq!(reply(&output)["typed"], true);
    assert_eq!(desk.typed(), format!("{USERNAME}<Tab>"));
}

#[test]
fn a_stuck_wtype_is_stopped() {
    let desk = Desk::new(login());
    write_script(
        &desk.path().join("wtype"),
        "#!/bin/sh\nexec /usr/bin/sleep 30\n",
    );
    let start = Instant::now();
    let output = desk.run(&[ID]);
    assert!(!output.status.success());
    assert_eq!(reply(&output)["typed"], true);
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_missing_wtype_is_explained() {
    let desk = Desk::new(login());
    fs::remove_file(desk.path().join("wtype")).unwrap();
    desk.assert_refused(&[ID], "install 'wtype'");
}

#[test]
fn errors_never_contain_the_password() {
    let desk = Desk::with_daemon(login(), true, 3);
    let output = desk.run(&[ID]);
    assert!(!output.status.success());
    assert_eq!(reply(&output)["ok"], false);
    for stream in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(stream);
        assert!(
            !text.contains(PASSWORD) && !text.contains(USERNAME),
            "{text}"
        );
    }
}

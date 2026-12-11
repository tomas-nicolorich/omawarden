use omawarden_engine::autotype::{autotype, AutotypeRequest};
use omawarden_engine::config::{Config, ConfigManager};
use serde_json::json;
use std::process::ExitCode;
use std::time::Duration;

pub(crate) fn run(
    id: &str,
    delay_ms: u64,
    expected_lock_generation: Option<u64>,
    cfg: &Config,
    config_mgr: &ConfigManager,
) -> ExitCode {
    let request = AutotypeRequest {
        id,
        delay: Duration::from_millis(delay_ms),
        expected_lock_generation,
    };
    let provider = omawarden_engine::typing::resolve_provider();
    let (reply, code) = match autotype(&request, cfg, config_mgr, &*provider) {
        Ok(name) => (json!({ "ok": true, "name": name }), ExitCode::SUCCESS),
        Err(error) => (
            json!({ "ok": false, "error": error.message, "typed": error.typed }),
            ExitCode::FAILURE,
        ),
    };
    println!("{}", serde_json::to_string_pretty(&reply).unwrap());
    code
}

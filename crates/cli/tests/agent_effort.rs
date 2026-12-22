//! `--effort`, its setting, and the request that goes out.

use serde_json::{json, Value};

#[path = "support/fake_gateway.rs"]
mod fake_gateway;
use fake_gateway::{first_request, gateway, greppy, text};

fn sent(home: &std::path::Path, flags: &[&str]) -> (Value, String) {
    let (endpoint, model) = gateway(Vec::new());
    let run = greppy(home)
        .args(["-p", "Say done", "--model", "test", "--endpoint", &endpoint])
        .args(["--skip-selfcheck", "--deadline-secs", "60"])
        .args(flags)
        .env_remove("GREPPY_EFFORT")
        .output()
        .unwrap();
    assert!(run.status.success(), "{}", text(&run));
    (first_request(&model)["output_config"].clone(), text(&run))
}

#[test]
fn effort_is_sent_only_when_somebody_asked_for_it() {
    let home = tempfile::tempdir().unwrap();
    assert_eq!(sent(home.path(), &[]).0, Value::Null);
    assert_eq!(
        sent(home.path(), &["--effort", "Medium"]).0,
        json!({"effort": "medium"})
    );

    // The setting holds for every run; the flag wins; the rest of the file stays.
    let settings = home.path().join("config/agent-settings.json");
    let mut stored: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings).unwrap_or("{}".into())).unwrap();
    stored["effort"] = json!("low");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    std::fs::write(&settings, stored.to_string()).unwrap();
    assert_eq!(sent(home.path(), &[]).0, json!({"effort": "low"}));
    assert_eq!(
        sent(home.path(), &["--effort", "high"]).0,
        json!({"effort": "high"})
    );

    // A typo in the setting is named and does not end the run.
    std::fs::write(&settings, r#"{"effort": "mittel"}"#).unwrap();
    let (effort, output) = sent(home.path(), &[]);
    assert_eq!(effort, Value::Null);
    assert!(
        output.contains("\"mittel\" is not one of low, medium"),
        "{output}"
    );

    let wrong = greppy(home.path())
        .args(["-p", "x", "--model", "test", "--effort", "mittel"])
        .output()
        .unwrap();
    assert!(!wrong.status.success());
}

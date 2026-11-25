mod support;

use std::env;
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::path::Path;
use std::time::Duration;

use diario_alerr::config::ConfigError;
use monitor_hub_sdk::settings::{Answer, VALIDATE_SETTINGS_LIMIT};
use monitor_hub_sdk::{DATA_DIR_ENV, NOT_LAUNCHED_BY_HUB};
use monitor_hub_sdk_testkit::settings::{check, command_with_document};
use serde_json::{Value, json};

use support::process::{COOKIE, RawExited, require_sh, run_exact, run_limited};

const BIN: &str = env!("CARGO_BIN_EXE_diario-alerr");
const MARKER: &str = "s3cr3t-marker";
const UNROUTABLE_DATABASE: &str = "postgres://diario:s3cr3t-marker@10.255.255.1:5432/diario";
const UNROUTABLE_GAZETTE: &str = "http://10.255.255.1:9/media";
const VALID: [(&str, &str); 5] = [
    ("DATABASE_URL", UNROUTABLE_DATABASE),
    ("WATCH_TERMS", "PAULO SANTOS"),
    ("CHECK_INTERVAL_MINUTES", "30"),
    ("START_AFTER", "2026-11-01"),
    ("GAZETTE_API_URL", UNROUTABLE_GAZETTE),
];
const LIMIT: Duration = VALIDATE_SETTINGS_LIMIT;
const QUICK: Duration = Duration::from_secs(1);
const NO_PROBLEMS: &str = "{\"problems\":[]}\n";

fn os_env(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
    pairs
        .iter()
        .map(|&(name, value)| (name.into(), value.into()))
        .collect()
}

// VALID with name set to value, plus the cookie.
fn valid_with(name: &str, value: OsString) -> Vec<(OsString, OsString)> {
    let mut env = os_env(&[COOKIE]);
    env.extend(
        os_env(&VALID)
            .into_iter()
            .filter(|(valid, _)| valid != name),
    );
    env.push((name.into(), value));
    env
}

fn validate(args: &[&str], env: &[(OsString, OsString)]) -> RawExited {
    let workdir = tempfile::tempdir().expect("working directory");
    run_exact(args, env, workdir.path(), LIMIT)
}

fn validate_document(document: &Value, env: &[(&str, &str)]) -> RawExited {
    let handed =
        command_with_document(BIN, &["validate-settings"], document.to_string().as_bytes())
            .expect("write the document");
    let mut command = handed.command;
    command.env(COOKIE.0, COOKIE.1).envs(env.iter().copied());
    run_limited(command, LIMIT)
}

// Failure messages print the output, so the secret is checked first, with a fixed message.
fn output(exited: &RawExited, secret: &str) -> (Option<i32>, String, String) {
    let stdout = String::from_utf8_lossy(&exited.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&exited.stderr).into_owned();
    assert!(!stdout.contains(secret), "stdout carries the secret");
    assert!(!stderr.contains(secret), "stderr carries the secret");
    (exited.status.code(), stdout, stderr)
}

fn answered(exited: &RawExited, code: i32, stdout: &str) {
    assert_eq!(
        output(exited, MARKER),
        (Some(code), stdout.to_owned(), String::new())
    );
}

fn entries(dir: &Path) -> Vec<OsString> {
    let mut names: Vec<OsString> = fs::read_dir(dir)
        .expect("read the directory")
        .map(|entry| entry.expect("a directory entry").file_name())
        .collect();
    names.sort();
    names
}

#[test]
fn settings_pass_the_hub_checks() {
    assert_eq!(check(env!("CARGO_MANIFEST_DIR"), BIN), Vec::<String>::new());
}

#[test]
fn a_valid_launch_environment_answers_no_problems_and_writes_nothing() {
    let workdir = tempfile::tempdir().expect("working directory");
    let tmp = tempfile::tempdir().expect("temporary directory");
    let data = tempfile::tempdir().expect("data directory");
    let settings = Path::new(env!("CARGO_MANIFEST_DIR")).join("settings.json");
    fs::copy(settings, workdir.path().join("settings.json")).expect("copy settings.json");
    let mut env = os_env(&VALID);
    env.extend([
        ("PATH".into(), env::var_os("PATH").unwrap_or_default()),
        ("TZ".into(), "America/Boa_Vista".into()),
        ("TMPDIR".into(), tmp.path().into()),
        (DATA_DIR_ENV.into(), data.path().into()),
        (COOKIE.0.into(), COOKIE.1.into()),
    ]);

    let exited = run_exact(&["validate-settings"], &env, workdir.path(), LIMIT);

    answered(&exited, 0, NO_PROBLEMS);
    assert!(exited.elapsed < QUICK, "took {:?}", exited.elapsed);
    assert_eq!(entries(tmp.path()), Vec::<OsString>::new());
    assert_eq!(entries(data.path()), Vec::<OsString>::new());
    assert_eq!(entries(workdir.path()), ["settings.json"]);
}

#[test]
fn an_empty_environment_lists_the_two_required_fields() {
    let exited = validate(&["validate-settings"], &[]);

    answered(
        &exited,
        1,
        "{\"problems\":[{\"path\":\"database_url\",\"message\":\"DATABASE_URL is empty: set the Postgres address\"},{\"path\":\"watch_terms\",\"message\":\"WATCH_TERMS is empty: set at least one name or registration number\"}]}\n",
    );
}

#[test]
fn every_problem_is_listed_at_once_without_the_secret() {
    let env = os_env(&[
        COOKIE,
        ("DATABASE_URL", UNROUTABLE_DATABASE),
        ("WATCH_TERMS", " , "),
        ("CHECK_INTERVAL_MINUTES", "half"),
        ("START_AFTER", "2026-11-01\nx"),
    ]);

    let exited = validate(&["validate-settings"], &env);

    answered(
        &exited,
        1,
        "{\"problems\":[{\"path\":\"watch_terms\",\"message\":\"WATCH_TERMS is empty: set at least one name or registration number\"},{\"path\":\"check_interval_minutes\",\"message\":\"CHECK_INTERVAL_MINUTES must be a positive number: \\\"half\\\"\"},{\"path\":\"start_after\",\"message\":\"START_AFTER must be a date (2006-01-02) or an RFC 3339 timestamp: \\\"2026-11-01\\\\nx\\\"\"}]}\n",
    );
    assert_eq!(
        exited.stdout.iter().filter(|&&byte| byte == b'\n').count(),
        1
    );
}

#[test]
fn a_document_on_descriptor_3_is_validated() {
    if !require_sh() {
        return;
    }
    let mut document = json!({
        "database_url": UNROUTABLE_DATABASE,
        "watch_terms": ["", "PAULO SANTOS"],
        "check_interval_minutes": "0",
    });

    let refused = validate_document(&document, &[]);

    answered(
        &refused,
        1,
        "{\"problems\":[{\"path\":\"check_interval_minutes\",\"message\":\"CHECK_INTERVAL_MINUTES must be a positive number: \\\"0\\\"\"}]}\n",
    );
    assert!(refused.elapsed < QUICK, "took {:?}", refused.elapsed);

    document["check_interval_minutes"] = json!("30");
    let mut env = VALID.to_vec();
    env.retain(|(name, _)| *name != "WATCH_TERMS");
    env.push(("WATCH_TERMS", ""));

    answered(&validate_document(&document, &env), 0, NO_PROBLEMS);
}

#[test]
fn a_secret_of_another_type_never_reaches_the_answer() {
    if !require_sh() {
        return;
    }
    let document = json!({"database_url": 8_675_309, "watch_terms": ["PAULO SANTOS"]});

    let exited = validate_document(&document, &[]);

    let (code, stdout, stderr) = output(&exited, "8675309");
    assert_eq!(
        (code, stdout.as_str(), stderr.as_str()),
        (
            Some(1),
            "{\"problems\":[{\"path\":\"database_url\",\"message\":\"must be string\"}]}\n",
            ""
        )
    );
}

#[test]
fn a_database_address_the_start_refuses_is_refused() {
    let no_password = "{\"problems\":[{\"path\":\"database_url\",\"message\":\"DATABASE_URL has no password: add the role's password to the URL\"}]}\n";
    let without_password = valid_with(
        "DATABASE_URL",
        "postgres://diario@10.255.255.1:5432/diario".into(),
    );

    let exited = validate(&["validate-settings"], &without_password);

    answered(&exited, 1, no_password);
    assert!(exited.elapsed < QUICK, "took {:?}", exited.elapsed);

    let session_check = format!("{UNROUTABLE_DATABASE}?target_session_attrs=read-write");
    answered(
        &validate(
            &["validate-settings"],
            &valid_with("DATABASE_URL", session_check.into()),
        ),
        1,
        "{\"problems\":[{\"path\":\"database_url\",\"message\":\"DATABASE_URL's target_session_attrs needs a session check the monitor does not run\"}]}\n",
    );

    if !require_sh() {
        return;
    }
    let document = json!({
        "database_url": "postgres://diario@10.255.255.1:5432/diario",
        "watch_terms": ["PAULO SANTOS"],
    });
    answered(&validate_document(&document, &[]), 1, no_password);
}

#[test]
fn a_database_url_that_is_not_utf8_is_refused_without_its_value() {
    let url = OsString::from_vec(b"postgres://diario:s3cr3t-marker\xff@h/d".to_vec());

    let exited = validate(&["validate-settings"], &valid_with("DATABASE_URL", url));

    answered(
        &exited,
        1,
        "{\"problems\":[{\"path\":\"database_url\",\"message\":\"DATABASE_URL is not valid UTF-8\"}]}\n",
    );
}

#[test]
fn a_value_that_is_not_utf8_is_reported_readably() {
    let interval = OsString::from_vec(b"3\xff0".to_vec());

    let exited = validate(
        &["validate-settings"],
        &valid_with("CHECK_INTERVAL_MINUTES", interval),
    );

    let (code, stdout, _) = output(&exited, MARKER);
    assert_eq!(code, Some(1));
    let answer: Answer = serde_json::from_str(&stdout).expect("an answer");
    let [problem] = &answer.problems[..] else {
        panic!("expected one problem: {stdout}");
    };
    assert_eq!(problem.path, "check_interval_minutes");
    let message = ConfigError::InvalidInterval("3\u{fffd}0".to_owned()).to_string();
    assert_eq!(problem.message, message);
}

#[test]
fn other_arguments_are_refused_as_before() {
    let refused = [
        &["validate-settings", "now"][..],
        &["monitor", "validate-settings"],
        &["Validate-Settings"],
    ];
    let mut env = os_env(&VALID);
    env.extend(os_env(&[COOKIE]));
    for args in refused {
        let exited = validate(args, &env);
        assert_eq!(
            output(&exited, MARKER),
            (Some(1), String::new(), format!("{NOT_LAUNCHED_BY_HUB}\n")),
            "{args:?}"
        );
    }
}

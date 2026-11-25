use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use monitor_hub_sdk::config::{self as sdk_config, LoadError};
use monitor_hub_sdk::settings::{self, Problem, Settings};
use serde::Deserialize;
use serde_json::Value;

use crate::text::{TooLong, term_pattern};
use crate::timestamp::{parse_date, parse_rfc3339, parse_wordpress_time};

pub(crate) const SETTINGS: &str = include_str!("../settings.json");

// serde's errors quote the refused value.
const DOCUMENT_MISMATCH: &str = "the configuration document does not match settings.json";

pub struct Config {
    pub database_url: String,
    pub terms: Vec<String>,
    pub interval: Duration,
    pub start_after: DateTime<Utc>,
    pub gazette_api_url: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Document {
    database_url: Option<String>,
    watch_terms: Option<Vec<String>>,
    check_interval_minutes: String,
    start_after: Option<String>,
    gazette_api_url: String,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("DATABASE_URL is empty: set the Postgres address")]
    MissingDatabaseUrl,
    #[error("WATCH_TERMS is empty: set at least one name or registration number")]
    MissingTerms,
    #[error("WATCH_TERMS term {position} ({size}) is too long to match: shorten it")]
    TermTooLong { position: usize, size: TooLong },
    #[error("CHECK_INTERVAL_MINUTES must be a positive number: {}", go_quote(.0))]
    InvalidInterval(String),
    #[error("START_AFTER must be a date (2006-01-02) or an RFC 3339 timestamp: {}", go_quote(.0))]
    InvalidStartAfter(String),
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("{}", joined(.problems))]
pub struct InvalidConfig {
    problems: Vec<Problem>,
}

impl InvalidConfig {
    pub fn problems(&self) -> &[Problem] {
        &self.problems
    }
}

impl From<LoadError> for InvalidConfig {
    fn from(err: LoadError) -> InvalidConfig {
        InvalidConfig {
            problems: err.problems(),
        }
    }
}

fn joined(problems: &[Problem]) -> String {
    let messages: Vec<&str> = problems.iter().map(|problem| &*problem.message).collect();
    messages.join("; ")
}

impl Config {
    // The SDK reads the hub's descriptor once per process, so the start calls this once.
    pub fn load(now: DateTime<Utc>) -> Result<Config, InvalidConfig> {
        Self::from_map(sdk_config::load(SETTINGS)?, now)
    }

    pub(crate) fn from_map(
        map: sdk_config::Document,
        now: DateTime<Utc>,
    ) -> Result<Config, InvalidConfig> {
        let problems = secret_problems(&declared()?, &map);
        if !problems.is_empty() {
            return Err(InvalidConfig { problems });
        }
        let document = serde_json::from_value(Value::Object(map)).map_err(|_| InvalidConfig {
            problems: vec![Problem::new("", DOCUMENT_MISMATCH)],
        })?;
        Self::from_document(document, now)
    }

    fn from_document(document: Document, now: DateTime<Utc>) -> Result<Config, InvalidConfig> {
        let mut problems = Vec::new();
        let database_url = document
            .database_url
            .filter(|url| !url.is_empty())
            .ok_or(ConfigError::MissingDatabaseUrl);
        let database_url = take(&mut problems, "database_url", database_url);
        let terms = watch_terms(&document.watch_terms.unwrap_or_default())
            .map_err(|found| problems.extend(found))
            .ok();
        let interval = parse_interval(&document.check_interval_minutes);
        let interval = take(&mut problems, "check_interval_minutes", interval);
        let start_after = parse_start_after(&document.start_after.unwrap_or_default(), now);
        let start_after = take(&mut problems, "start_after", start_after);
        let (Some(database_url), Some(terms), Some(interval), Some(start_after)) =
            (database_url, terms, interval, start_after)
        else {
            return Err(InvalidConfig { problems });
        };
        Ok(Config {
            database_url,
            terms,
            interval,
            start_after,
            gazette_api_url: document.gazette_api_url,
        })
    }
}

fn declared() -> Result<Settings, InvalidConfig> {
    settings::parse(SETTINGS.as_bytes()).map_err(|err| LoadError::from(err).into())
}

// Checked before serde, whose type errors would quote the secret.
fn secret_problems(settings: &Settings, map: &sdk_config::Document) -> Vec<Problem> {
    let refused = |value: &Value| !value.is_string() && !value.is_null();
    settings
        .fields
        .iter()
        .filter(|field| field.secret && map.get(&field.name).is_some_and(refused))
        .map(|field| Problem::new(&field.name, "must be string"))
        .collect()
}

fn take<T>(problems: &mut Vec<Problem>, path: &str, result: Result<T, ConfigError>) -> Option<T> {
    result
        .map_err(|err| problems.push(Problem::new(path, err.to_string())))
        .ok()
}

// A path names the item in the document; a message counts only the terms kept.
fn watch_terms(items: &[String]) -> Result<Vec<String>, Vec<Problem>> {
    let kept: Vec<(usize, &str)> = items
        .iter()
        .map(|item| item.trim())
        .enumerate()
        .filter(|(_, term)| !term.is_empty())
        .collect();
    if kept.is_empty() {
        let message = ConfigError::MissingTerms.to_string();
        return Err(vec![Problem::new("watch_terms", message)]);
    }
    let problems: Vec<Problem> = kept
        .iter()
        .enumerate()
        .filter_map(|(position, &(index, term))| {
            let size = term_pattern(term).err()?;
            let err = ConfigError::TermTooLong {
                position: position + 1,
                size,
            };
            Some(Problem::new(
                format!("watch_terms[{index}]"),
                err.to_string(),
            ))
        })
        .collect();
    if !problems.is_empty() {
        return Err(problems);
    }
    Ok(kept.into_iter().map(|(_, term)| term.to_owned()).collect())
}

pub(crate) fn parse_interval(raw: &str) -> Result<Duration, ConfigError> {
    parse_go_float(raw)
        .and_then(minutes_to_duration)
        .ok_or_else(|| ConfigError::InvalidInterval(raw.to_owned()))
}

fn minutes_to_duration(minutes: f64) -> Option<Duration> {
    const NANOS_PER_MINUTE: f64 = 60_000_000_000.0;
    const DURATION_LIMIT_NANOS: f64 = 9_223_372_036_854_775_808.0;
    let nanos = (minutes * NANOS_PER_MINUTE).trunc();
    (1.0..DURATION_LIMIT_NANOS)
        .contains(&nanos)
        .then(|| Duration::from_nanos(nanos as u64))
}

fn parse_go_float(raw: &str) -> Option<f64> {
    if !is_go_decimal_float(raw) {
        return None;
    }
    raw.replace('_', "").parse().ok()
}

fn is_go_decimal_float(raw: &str) -> bool {
    let unsigned = raw.strip_prefix(['+', '-']).unwrap_or(raw);
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent)),
        None => (unsigned, None),
    };
    is_go_mantissa(mantissa)
        && exponent.is_none_or(is_go_exponent)
        && underscores_sit_between_digits(unsigned)
}

fn is_go_mantissa(mantissa: &str) -> bool {
    let bytes = mantissa.as_bytes();
    bytes.iter().any(u8::is_ascii_digit)
        && bytes.iter().filter(|&&byte| byte == b'.').count() <= 1
        && bytes
            .iter()
            .all(|&byte| byte.is_ascii_digit() || byte == b'.' || byte == b'_')
}

fn is_go_exponent(exponent: &str) -> bool {
    let digits = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
    digits.starts_with(|c: char| c.is_ascii_digit())
        && digits
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'_')
}

fn underscores_sit_between_digits(number: &str) -> bool {
    let bytes = number.as_bytes();
    let is_digit_at = |at: Option<usize>| {
        at.and_then(|at| bytes.get(at))
            .is_some_and(u8::is_ascii_digit)
    };
    bytes
        .iter()
        .enumerate()
        .filter(|&(_, &byte)| byte == b'_')
        .all(|(at, _)| is_digit_at(at.checked_sub(1)) && is_digit_at(Some(at + 1)))
}

fn parse_start_after(raw: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>, ConfigError> {
    if raw.is_empty() {
        return Ok(now - TimeDelta::hours(72));
    }
    [parse_rfc3339, parse_wordpress_time, parse_date]
        .iter()
        .find_map(|parse| parse(raw))
        .ok_or_else(|| ConfigError::InvalidStartAfter(raw.to_owned()))
}

pub(crate) fn go_quote(raw: &str) -> String {
    let mut quoted = String::from("\"");
    for c in raw.chars() {
        push_go_escaped(&mut quoted, c);
    }
    quoted.push('"');
    quoted
}

fn push_go_escaped(quoted: &mut String, c: char) {
    let named = [
        ('\u{7}', "\\a"),
        ('\u{8}', "\\b"),
        ('\u{c}', "\\f"),
        ('\n', "\\n"),
        ('\r', "\\r"),
        ('\t', "\\t"),
        ('\u{b}', "\\v"),
        ('"', "\\\""),
        ('\\', "\\\\"),
    ];
    if let Some((_, escape)) = named.iter().find(|(named, _)| *named == c) {
        quoted.push_str(escape);
        return;
    }
    if is_go_printable(c) {
        quoted.push(c);
        return;
    }
    let code = u32::from(c);
    let escape = match code {
        0..0x80 => format!("\\x{code:02x}"),
        0x80..0x10000 => format!("\\u{code:04x}"),
        _ => format!("\\U{code:08x}"),
    };
    quoted.push_str(&escape);
}

fn is_go_printable(c: char) -> bool {
    if c.is_ascii() {
        return !c.is_ascii_control();
    }
    let probe = format!("a{c}");
    probe.escape_debug().to_string() == probe
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::time::Duration;

    use chrono::{DateTime, Utc};
    use monitor_hub_sdk::config::from_lookup;
    use monitor_hub_sdk::settings::{Problem, parse};
    use monitor_hub_sdk_testkit::settings::assert_no_drift;
    use serde::Deserialize;
    use serde_json::{Map, Value, json};

    use super::{
        Config, ConfigError, Document, InvalidConfig, SETTINGS, parse_interval, parse_start_after,
    };
    use crate::golden::golden;

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ConfigVectors {
        split_terms: Vec<SplitTermsCase>,
        start_after: Vec<StartAfterCase>,
        interval: Vec<IntervalCase>,
        required: Vec<RequiredCase>,
        precedence: Vec<PrecedenceCase>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SplitTermsCase {
        input: String,
        output: Vec<String>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StartAfterCase {
        input: String,
        now: String,
        output: Option<String>,
        error: Option<String>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct IntervalCase {
        input: String,
        nanoseconds: Option<u128>,
        error: Option<String>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RequiredCase {
        database_url: String,
        watch_terms: String,
        error: Option<String>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PrecedenceCase {
        database_url: String,
        watch_terms: String,
        check_interval_minutes: String,
        start_after: String,
        error: Option<String>,
    }

    const DATABASE: (&str, &str) = ("DATABASE_URL", "postgres://x@db/diario");
    const DECLARED_GAZETTE: &str = "https://diarios.al.rr.leg.br/wp-json/wp/v2/media";

    fn utc(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw).unwrap().to_utc()
    }

    fn now() -> DateTime<Utc> {
        utc("2026-11-09T12:00:00Z")
    }

    fn lookup<'a>(env: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |key| {
            env.iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| OsString::from(value))
        }
    }

    fn load_env(env: &[(&str, &str)]) -> Result<Config, InvalidConfig> {
        let settings = parse(SETTINGS.as_bytes()).expect("settings.json");
        let map = from_lookup(&settings, lookup(env))?;
        Config::from_map(map, now())
    }

    fn first_problem_of(env: &[(&str, &str)]) -> Option<String> {
        load_env(env)
            .err()
            .map(|error| error.problems()[0].message.clone())
    }

    fn error_of(env: &[(&str, &str)]) -> Option<String> {
        load_env(env).err().map(|error| error.to_string())
    }

    // A valid document with key set to value.
    fn document_with(key: &str, value: Value) -> Map<String, Value> {
        let Value::Object(mut document) = json!({
            "database_url": "postgres://x@db/diario",
            "watch_terms": ["PAULO SANTOS"],
            "check_interval_minutes": "30",
            "gazette_api_url": "http://10.255.255.1:9/media",
        }) else {
            unreachable!()
        };
        document.insert(key.to_owned(), value);
        document
    }

    fn problems_of(document: Map<String, Value>) -> Vec<Problem> {
        Config::from_map(document, now())
            .err()
            .expect("the document has problems")
            .problems()
            .to_vec()
    }

    fn problems(pairs: &[(&str, &str)]) -> Vec<Problem> {
        pairs
            .iter()
            .map(|&(path, message)| Problem::new(path, message))
            .collect()
    }

    fn expected<T>(output: Option<T>, error: Option<&str>, input: &str) -> Result<T, String> {
        match (output, error) {
            (Some(value), None) => Ok(value),
            (None, Some(message)) => Err(message.to_owned()),
            _ => panic!("case {input:?} needs exactly one of output and error"),
        }
    }

    #[test]
    fn config_matches_go() {
        let vectors: ConfigVectors = golden!("config.json");
        assert!(!vectors.split_terms.is_empty());
        assert!(!vectors.start_after.is_empty());
        assert!(!vectors.interval.is_empty());
        assert!(!vectors.required.is_empty());
        assert!(!vectors.precedence.is_empty());
        let first_message = |error: InvalidConfig| error.problems()[0].message.clone();
        for case in &vectors.split_terms {
            let env = [DATABASE, ("WATCH_TERMS", case.input.as_str())];
            let want = match case.output.is_empty() {
                true => Err(ConfigError::MissingTerms.to_string()),
                false => Ok(case.output.clone()),
            };
            let got = load_env(&env)
                .map(|config| config.terms)
                .map_err(first_message);
            assert_eq!(got, want, "{:?}", case.input);
        }
        for case in &vectors.start_after {
            let want = expected(
                case.output.as_deref().map(utc),
                case.error.as_deref(),
                &case.input,
            );
            let got = parse_start_after(&case.input, utc(&case.now)).map_err(|e| e.to_string());
            assert_eq!(got, want, "{:?}", case.input);
        }
        for case in &vectors.interval {
            let env = [
                DATABASE,
                ("WATCH_TERMS", "PAULO SANTOS"),
                ("CHECK_INTERVAL_MINUTES", case.input.as_str()),
            ];
            let want = expected(case.nanoseconds, case.error.as_deref(), &case.input);
            let got = load_env(&env)
                .map(|config| config.interval.as_nanos())
                .map_err(first_message);
            assert_eq!(got, want, "{:?}", case.input);
        }
        for case in &vectors.required {
            let env = [
                ("DATABASE_URL", case.database_url.as_str()),
                ("WATCH_TERMS", case.watch_terms.as_str()),
            ];
            assert_eq!(first_problem_of(&env), case.error, "{env:?}");
        }
        for case in &vectors.precedence {
            let env = [
                ("DATABASE_URL", case.database_url.as_str()),
                ("WATCH_TERMS", case.watch_terms.as_str()),
                (
                    "CHECK_INTERVAL_MINUTES",
                    case.check_interval_minutes.as_str(),
                ),
                ("START_AFTER", case.start_after.as_str()),
            ];
            assert_eq!(first_problem_of(&env), case.error, "{env:?}");
        }
    }

    #[test]
    fn the_document_fields_reach_the_config() {
        let document = json!({
            "database_url": "postgres://x@db/diario",
            "watch_terms": ["PAULO SANTOS", "0034712k"],
            "check_interval_minutes": "0.5",
            "start_after": "2026-11-01",
            "gazette_api_url": "http://gazette.lan/media",
        });
        let Value::Object(document) = document else {
            unreachable!()
        };
        let config = Config::from_map(document, now()).unwrap();
        assert_eq!(config.database_url, "postgres://x@db/diario");
        assert_eq!(config.terms, ["PAULO SANTOS", "0034712k"]);
        assert_eq!(config.interval, Duration::from_secs(30));
        assert_eq!(config.start_after, utc("2026-11-01T00:00:00Z"));
        assert_eq!(config.gazette_api_url, "http://gazette.lan/media");

        let terms = ("WATCH_TERMS", "PAULO SANTOS");
        let declared = load_env(&[DATABASE, terms]).unwrap();
        assert_eq!(declared.gazette_api_url, DECLARED_GAZETTE);
        assert_eq!(declared.interval, Duration::from_secs(30 * 60));
        let empty_url = load_env(&[DATABASE, terms, ("GAZETTE_API_URL", "")]).unwrap();
        assert_eq!(empty_url.gazette_api_url, DECLARED_GAZETTE);
    }

    #[test]
    fn starts_three_days_back_without_start_after() {
        let config = load_env(&[DATABASE, ("WATCH_TERMS", "x")]).unwrap();
        assert_eq!(config.start_after, utc("2026-11-06T12:00:00Z"));
        assert_eq!(config.interval, Duration::from_secs(30 * 60));
    }

    #[test]
    fn declared_defaults_are_todays_values() {
        let settings = parse(SETTINGS.as_bytes()).expect("settings.json");
        let default_of = |name: &str| {
            let field = settings.fields.iter().find(|field| field.name == name);
            field.expect(name).default.clone()
        };
        assert_eq!(default_of("check_interval_minutes"), Some(json!("30")));
        assert_eq!(default_of("gazette_api_url"), Some(json!(DECLARED_GAZETTE)));
        assert_eq!(default_of("start_after"), None);
        assert_eq!(
            parse_interval(""),
            Err(ConfigError::InvalidInterval(String::new()))
        );
    }

    #[test]
    fn settings_json_and_the_document_agree() {
        assert_no_drift::<Document>(SETTINGS);
        assert_eq!(
            problems_of(document_with("extra", json!("x"))),
            problems(&[(
                "",
                "the configuration document does not match settings.json"
            )])
        );
    }

    #[test]
    fn rejects_invalid_values() {
        let database = ("DATABASE_URL", "postgres://db");
        let terms = ("WATCH_TERMS", "x");
        let cases: [(&[(&str, &str)], &str); 5] = [
            (&[terms], "DATABASE_URL is empty: set the Postgres address"),
            (
                &[database, ("WATCH_TERMS", " , ")],
                "WATCH_TERMS is empty: set at least one name or registration number",
            ),
            (
                &[database, terms, ("CHECK_INTERVAL_MINUTES", "0")],
                "CHECK_INTERVAL_MINUTES must be a positive number: \"0\"",
            ),
            (
                &[database, terms, ("CHECK_INTERVAL_MINUTES", "half")],
                "CHECK_INTERVAL_MINUTES must be a positive number: \"half\"",
            ),
            (
                &[database, terms, ("START_AFTER", "01/11/2026")],
                "START_AFTER must be a date (2006-01-02) or an RFC 3339 timestamp: \"01/11/2026\"",
            ),
        ];
        for (env, message) in cases {
            assert_eq!(error_of(env).as_deref(), Some(message), "{env:?}");
        }
    }

    #[test]
    fn every_problem_is_reported_with_its_path() {
        let env = [
            ("DATABASE_URL", ""),
            ("WATCH_TERMS", " , "),
            ("CHECK_INTERVAL_MINUTES", "half"),
            ("START_AFTER", "01/11/2026"),
        ];
        let want = [
            (
                "database_url",
                "DATABASE_URL is empty: set the Postgres address",
            ),
            (
                "watch_terms",
                "WATCH_TERMS is empty: set at least one name or registration number",
            ),
            (
                "check_interval_minutes",
                "CHECK_INTERVAL_MINUTES must be a positive number: \"half\"",
            ),
            (
                "start_after",
                "START_AFTER must be a date (2006-01-02) or an RFC 3339 timestamp: \"01/11/2026\"",
            ),
        ];
        let error = load_env(&env).err().expect("four problems");
        assert_eq!(error.problems(), problems(&want));
        let joined = want.map(|(_, message)| message).join("; ");
        assert_eq!(error.to_string(), joined);
    }

    #[test]
    fn page_lists_are_trimmed_and_point_at_their_items() {
        let items = json!([" PAULO SANTOS ", "", "0034712k"]);
        let config = Config::from_map(document_with("watch_terms", items), now()).unwrap();
        assert_eq!(config.terms, ["PAULO SANTOS", "0034712k"]);

        let long_name = vec!["PAULO"; 32].join(" ");
        assert_eq!(
            problems_of(document_with("watch_terms", json!(["", long_name]))),
            problems(&[(
                "watch_terms[1]",
                "WATCH_TERMS term 1 (32 words) is too long to match: shorten it"
            )])
        );
        assert_eq!(
            problems_of(document_with(
                "watch_terms",
                json!([long_name, " ", "x", long_name])
            )),
            problems(&[
                (
                    "watch_terms[0]",
                    "WATCH_TERMS term 1 (32 words) is too long to match: shorten it"
                ),
                (
                    "watch_terms[3]",
                    "WATCH_TERMS term 3 (32 words) is too long to match: shorten it"
                ),
            ])
        );
        assert_eq!(
            problems_of(document_with("watch_terms", json!(["", " "]))),
            problems(&[(
                "watch_terms",
                "WATCH_TERMS is empty: set at least one name or registration number"
            )])
        );
    }

    #[test]
    fn rejects_a_term_too_long_to_match() {
        let database = ("DATABASE_URL", "postgres://db");
        let longest_name = vec!["PAULO"; 31].join(" ");
        let accepted = format!("PAULO SANTOS, {longest_name}");
        let config = load_env(&[database, ("WATCH_TERMS", &accepted)]);
        assert_eq!(
            config.map(|config| config.terms).ok(),
            Some(vec!["PAULO SANTOS".to_owned(), longest_name])
        );

        let long_name = format!("PAULO SANTOS, {}", vec!["PAULO"; 32].join(" "));
        let long_registration = "0034712k".repeat(1000);
        let cases = [
            (
                long_name.as_str(),
                "WATCH_TERMS term 2 (32 words) is too long to match: shorten it",
            ),
            (
                long_registration.as_str(),
                "WATCH_TERMS term 1 (8000 characters) is too long to match: shorten it",
            ),
        ];
        for (terms, message) in cases {
            let env = [database, ("WATCH_TERMS", terms)];
            assert_eq!(error_of(&env).as_deref(), Some(message), "{message}");
        }
    }

    #[test]
    fn parse_start_after_accepts_dates_and_timestamps() {
        let cases = [
            ("2026-11-01", "2026-11-01T00:00:00Z"),
            ("2026-11-01T08:30:00", "2026-11-01T08:30:00Z"),
            ("2026-11-01T08:30:00-04:00", "2026-11-01T12:30:00Z"),
        ];
        for (raw, want) in cases {
            assert_eq!(parse_start_after(raw, now()), Ok(utc(want)), "{raw:?}");
        }
    }

    #[test]
    fn unusable_intervals_are_rejected() {
        let raws = [
            "inf", "-inf", "+Inf", "Infinity", "NaN", "1e300", "1e400", "1e1_0", "1e-12", "1e-400",
            "0x1p4",
        ];
        for raw in raws {
            assert_eq!(
                parse_interval(raw),
                Err(ConfigError::InvalidInterval(raw.to_owned())),
                "{raw:?}"
            );
        }
        let env = [
            ("DATABASE_URL", "postgres://db"),
            ("WATCH_TERMS", "x"),
            ("CHECK_INTERVAL_MINUTES", "1e300"),
        ];
        assert_eq!(
            error_of(&env).as_deref(),
            Some("CHECK_INTERVAL_MINUTES must be a positive number: \"1e300\"")
        );
    }

    #[test]
    fn interval_accepts_the_go_float_syntax() {
        let accepted = [
            ("1.5_0", 90),
            ("0_5", 300),
            ("00.5", 30),
            ("1.", 60),
            ("1E1", 600),
            ("1e+1", 600),
            ("1e01", 600),
            ("1e-1", 6),
        ];
        for (raw, seconds) in accepted {
            assert_eq!(
                parse_interval(raw),
                Ok(Duration::from_secs(seconds)),
                "{raw:?}"
            );
        }
        let rejected = [
            "1__0", "_1", "1_", "1_.5", "1._5", "1e_1", "+_1", ".", "e1", "1e", "1e+", "1..5",
            "0x10", "\u{ff11}", "5 ",
        ];
        for raw in rejected {
            assert_eq!(
                parse_interval(raw),
                Err(ConfigError::InvalidInterval(raw.to_owned())),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn rejected_values_are_quoted_like_go() {
        let cases = [
            ("a\u{7}b", r#""a\ab""#),
            ("tab\there", r#""tab\there""#),
            ("it's", r#""it's""#),
            ("a\u{a0}b", r#""a\u00a0b""#),
            ("a\u{200b}b", r#""a\u200bb""#),
            ("Jos\u{e9}", "\"Jos\u{e9}\""),
            ("a\u{301}", "\"a\u{301}\""),
            ("\u{7f}", r#""\x7f""#),
            ("\u{1f600}", "\"\u{1f600}\""),
            ("\u{e0001}", r#""\U000e0001""#),
            ("back\\slash\"q", r#""back\\slash\"q""#),
            ("\u{85}", r#""\u0085""#),
        ];
        for (raw, quoted) in cases {
            assert_eq!(
                ConfigError::InvalidStartAfter(raw.to_owned()).to_string(),
                format!(
                    "START_AFTER must be a date (2006-01-02) or an RFC 3339 timestamp: {quoted}"
                ),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn the_database_url_never_reaches_formatted_output() {
        trait AmbiguousIfFormattable<Marker> {
            fn check() {}
        }
        impl<T: ?Sized> AmbiguousIfFormattable<()> for T {}
        impl<T: ?Sized + std::fmt::Debug> AmbiguousIfFormattable<u8> for T {}
        impl<T: ?Sized + std::fmt::Display> AmbiguousIfFormattable<u16> for T {}
        <Config as AmbiguousIfFormattable<_>>::check();
        <Document as AmbiguousIfFormattable<_>>::check();

        let secret = "s3cr3t-marker";
        let url = format!("postgres://diario:{secret}@db/diario");
        let env = [
            ("DATABASE_URL", url.as_str()),
            ("WATCH_TERMS", " , "),
            ("CHECK_INTERVAL_MINUTES", "half"),
            ("START_AFTER", "01/11/2026"),
        ];
        let error = load_env(&env).err().expect("three problems");
        assert_eq!(error.problems().len(), 3);
        assert!(!error.to_string().contains(secret));
        assert!(!format!("{error:?}").contains(secret));
    }

    #[test]
    fn a_secret_of_another_type_is_refused_without_its_value() {
        let marker = "8675309";
        for value in [json!(8_675_309), json!(true), json!(1.5)] {
            let error = Config::from_map(document_with("database_url", value.clone()), now())
                .err()
                .expect("a problem");
            assert_eq!(
                error.problems(),
                problems(&[("database_url", "must be string")]),
                "{value}"
            );
            assert!(!error.to_string().contains(marker), "{value}");
            assert!(!format!("{error:?}").contains(marker), "{value}");
        }
        assert_eq!(
            problems_of(document_with("database_url", Value::Null)),
            problems(&[(
                "database_url",
                "DATABASE_URL is empty: set the Postgres address"
            )])
        );
    }
}

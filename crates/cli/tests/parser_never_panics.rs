//! Fuzz-style property tests: the log parser reads untrusted files, so arbitrary input
//! must give a log or an error, never a panic. (cargo-fuzz needs nightly; proptest
//! runs on stable in every CI job.) More cases: `PROPTEST_CASES=100000`.

use proptest::prelude::*;
use ratelab_cli::logs::{Format, parse, parse_time};

fn formats() -> impl Strategy<Value = Format> {
    prop::sample::select(vec![Format::Auto, Format::Clf, Format::Csv, Format::Jsonl])
}

/// Lines that look almost like real logs, so the parser goes past its first checks.
fn log_like() -> impl Strategy<Value = String> {
    let line = prop_oneof![
        r#"[0-9.]{1,15} - - \[[0-9]{1,2}/[A-Za-z]{3}/[0-9]{4}:[0-9:]{8} [+-][0-9]{4}\] "GET /[a-z]{0,5} HTTP/1.0" [0-9]{3} [0-9-]{1,5}"#,
        r#"\{"(time|ts|timestamp)": ?"?[0-9TZ:.-]{0,30}"?, ?"(key|ip|user)": ?"[a-z0-9]{0,8}"\}"#,
        r#"[a-z0-9,:\-T. "]{0,60}"#,
        ".{0,80}",
    ];
    prop::collection::vec(line, 0..20).prop_map(|v| v.join("\n"))
}

proptest! {
    #[test]
    fn arbitrary_bytes_never_panic(text in ".{0,400}", format in formats()) {
        let _ = parse(&text, format, None, None);
    }

    #[test]
    fn log_like_text_never_panics(
        header in prop::option::of("(time|ts),(key|ip|user)(,[a-z]{1,5}){0,3}"),
        body in log_like(),
        format in formats(),
        columns in prop::option::of(("[a-z]{1,6}", "[a-z]{1,6}")),
    ) {
        let text = match header {
            Some(h) => format!("{h}\n{body}"),
            None => body,
        };
        let (t, k) = match &columns {
            Some((t, k)) => (Some(t.as_str()), Some(k.as_str())),
            None => (None, None),
        };
        let _ = parse(&text, format, t, k);
    }

    #[test]
    fn time_parser_never_panics(s in ".{0,40}", n in any::<i64>()) {
        let _ = parse_time(&s);
        let _ = parse_time(&n.to_string());
        let _ = parse_time(&format!("{n}.{n}"));
    }
}

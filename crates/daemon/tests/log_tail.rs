//! `log-tail`: what leaves the host of the Runner's own log. The cases come from how a secret could get out: held
//! values in every form a log writes them, values cut by lines, the window or a write under way, shapes of secrets
//! nobody holds, and the console asking cleverly (`contains`, a path).

use std::fmt::Write as _;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use cf_daemon::log_tail::{
    self, Args, HELD_MIN, Held, LINE_MAX, LOG_MAX, REMOVED, Tail, WINDOW, filter, log_file, read_window, run,
    secret_env, tail,
};
use proptest::prelude::*;
use serde_json::json;

fn held(values: &[&str]) -> Held {
    Held::new(values.iter().map(|value| value.to_string()))
}

fn filtered(text: &str, values: &[&str]) -> String {
    filter(text, &held(values))
}

fn lines(n: usize) -> Args {
    Args {
        lines: n,
        contains: None,
    }
}

fn tail_of(text: &str, held: &Held, args: &Args) -> Tail {
    tail(text.as_bytes(), true, held, args)
}

// ---- held values ----

#[test]
fn a_held_value_goes_wherever_it_is_even_glued_to_other_text() {
    assert_eq!(
        filtered("before Zq9!x#Lm2w after\nxxZq9!x#Lm2wyy", &["Zq9!x#Lm2w"]),
        "before [removed] after\nxx[removed]yy"
    );
}

#[test]
fn a_held_value_of_seven_characters_stays_and_one_of_eight_goes() {
    assert_eq!(HELD_MIN, 8);
    assert_eq!(
        filtered("ab!cd#e fg!hi#jk", &["ab!cd#e", "fg!hi#jk"]),
        "ab!cd#e [removed]"
    );
    // Characters, not bytes: seven of two bytes each are still too short to look for.
    assert_eq!(filtered("ééééééé", &["ééééééé"]), "ééééééé");
    assert_eq!(filtered("x éééééééé y", &["éééééééé"]), "x [removed] y");
}

#[test]
fn an_empty_or_one_character_value_shreds_nothing() {
    let none = held(&["", "a", "e"]);
    assert!(none.is_empty());
    assert_eq!(filter("a e a e", &none), "a e a e");
}

#[test]
fn a_held_value_that_starts_another_leaves_nothing_of_the_longer() {
    assert_eq!(
        filtered("x Pq7!rs#tUV9! y Pq7!rs#t z", &["Pq7!rs#t", "Pq7!rs#tUV9!"]),
        "x [removed] y [removed] z"
    );
}

#[test]
fn the_same_value_twice_in_a_line_goes_twice_and_back_to_back_goes_once() {
    assert_eq!(
        filtered("Pq7!rs#t and Pq7!rs#t", &["Pq7!rs#t"]),
        "[removed] and [removed]"
    );
    assert_eq!(filtered("Pq7!rs#tPq7!rs#t.", &["Pq7!rs#t"]), "[removed].");
}

#[test]
fn a_held_value_in_json_or_a_debug_print_goes_with_its_escapes() {
    let value = r#"pa"ss\wo!rd"#;
    let json = serde_json::to_string(&json!({"note": value, "n": 1})).expect("json");
    assert_eq!(json, r#"{"n":1,"note":"pa\"ss\\wo!rd"}"#);
    assert_eq!(filtered(&json, &[value]), r#"{"n":1,"note":"[removed]"}"#);
    let debug = format!("note={value:?}");
    assert_eq!(filtered(&debug, &[value]), r#"note="[removed]""#);
}

#[test]
fn a_held_value_goes_where_json_and_debug_escape_it_differently() {
    // JSON writes a control character as `\u0007`, Debug as `\u{7}`; Debug escapes a zero-width space, JSON does not.
    let bell = "pass\u{7}word-0001";
    let json = serde_json::to_string(&json!({"note": bell})).expect("json");
    assert_eq!(json, r#"{"note":"pass\u0007word-0001"}"#);
    assert_eq!(filtered(&json, &[bell]), r#"{"note":"[removed]"}"#);
    assert_eq!(
        filtered(&format!("note={bell:?}"), &[bell]),
        r#"note="[removed]""#
    );
    let hidden = "pass\u{200b}word-0002";
    let debug = format!("note={hidden:?}");
    assert_eq!(debug, r#"note="pass\u{200b}word-0002""#);
    assert_eq!(filtered(&debug, &[hidden]), r#"note="[removed]""#);
    let json = serde_json::to_string(&json!({"note": hidden})).expect("json");
    assert_eq!(filtered(&json, &[hidden]), r#"{"note":"[removed]"}"#);
}

#[test]
fn a_held_value_with_a_line_break_goes_however_the_logger_wrote_the_break() {
    let value = "first!line\nsecond#line";
    // As a debug print writes it: `\n`.
    assert_eq!(
        filtered(&format!("value={value:?} end"), &[value]),
        r#"value="[removed]" end"#
    );
    // As the Runner's logger writes a text field: the break made a space.
    assert_eq!(filtered("a first!line second#line b", &[value]), "a [removed] b");
    // As it is: one removal on each of its lines, the lines kept.
    assert_eq!(
        filtered("a first!line\nsecond#line b", &[value]),
        "a [removed]\n[removed] b"
    );
    assert_eq!(
        filtered("a first!line\r\nsecond#line b", &[value]),
        "a [removed]\n[removed] b"
    );
}

#[test]
fn a_held_value_wrapped_over_lines_goes_in_both_halves() {
    assert_eq!(
        filtered(
            "key part One!Two#Thr\n    ee$Four%Five end",
            &["One!Two#Three$Four%Five"]
        ),
        "key part [removed]\n[removed] end"
    );
}

#[test]
fn a_held_value_url_encoded_goes_in_any_case_of_its_escapes_and_the_rest_of_the_url_stays() {
    let value = "p@ss/w0rd+=!";
    for encoded in [
        "p%40ss%2Fw0rd%2B%3D%21",
        "p%40ss%2fw0rd%2b%3d%21",
        "p%40ss/w0rd+%3D!",
    ] {
        assert_eq!(
            filtered(
                &format!("GET https://h.example/cb?state={encoded}&x=1 200"),
                &[value]
            ),
            "GET https://h.example/cb?state=[removed]&x=1 200",
            "{encoded}"
        );
    }
    // A form writes a space as `+`.
    assert_eq!(
        filtered("q=my+pass+word%21&z=2", &["my pass word!"]),
        "q=[removed]&z=2"
    );
}

#[test]
fn a_held_value_base64_encoded_inside_more_goes_at_each_alignment_in_both_alphabets() {
    let value = "s3cr!t#p?w";
    for before in ["", "a", "ab"] {
        let plain = format!("{before}{value}>");
        for encoded in [STANDARD.encode(&plain), URL_SAFE_NO_PAD.encode(&plain)] {
            assert!(encoded.len() < 40, "short of a run: {encoded}");
            let out = filtered(&format!("blob {encoded} end"), &[value]);
            assert!(out.contains(REMOVED), "{before:?} {encoded} -> {out}");
            // What is left of the encoding is the few characters made partly of what is around the value: at most 3
            // before (2 bytes before it) and 2 after, with the padding.
            let (head, rest) = out
                .trim_start_matches("blob ")
                .trim_end_matches(" end")
                .split_once(REMOVED)
                .expect("removed once");
            assert!(head.len() <= 3, "{before:?} {encoded} -> {out}");
            assert!(
                rest.trim_end_matches('=').len() <= 2,
                "{before:?} {encoded} -> {out}"
            );
        }
    }
}

#[test]
fn a_long_held_values_base64_goes_by_its_shape() {
    let value = "a long held value with spaces, of more than sixty-four bytes in all!";
    assert!(value.len() > 64);
    let encoded = STANDARD_NO_PAD.encode(value);
    assert_eq!(filtered(&format!("x {encoded} y"), &[value]), "x [removed] y");
}

#[test]
fn the_values_of_secret_environment_variables_are_held_and_no_others() {
    let vars = [
        ("GITHUB_TOKEN", "v1"),
        ("my_api_key", "v2"),
        ("Db_Password", "v3"),
        ("APP_SECRET", "v4"),
        ("TOKEN", "no1"),
        ("KEY_ID", "no2"),
        ("SECRETS", "no3"),
        ("PATH", "no4"),
        ("X_PASSWORD_FILE", "no5"),
        ("MYTOKEN", "no6"),
    ];
    let found: Vec<String> = secret_env(vars.iter().map(|(n, v)| ((*n).into(), (*v).into()))).collect();
    assert_eq!(found, ["v1", "v2", "v3", "v4"]);
}

#[test]
fn a_value_wrapped_anywhere_in_the_process_is_held_now() {
    let token = cf_secret::Secret::new("Wrapped!Held#Token-0042".to_string());
    let now = log_tail::held_now();
    assert_eq!(filter("x Wrapped!Held#Token-0042 y", &now), "x [removed] y");
    drop(token);
}

// ---- shapes ----

#[test]
fn githubs_tokens_go_by_their_prefix_even_glued_to_a_word() {
    for prefix in ["ghs_", "ghp_", "gho_", "ghu_", "ghr_", "github_pat_"] {
        let token = format!("{prefix}16C7e42F292c6912E77");
        assert_eq!(filtered(&format!("a {token} b"), &[]), "a [removed] b");
        assert_eq!(filtered(&format!("token{token}."), &[]), "token[removed].");
    }
    assert_eq!(filtered("the ghs_ prefix", &[]), "the ghs_ prefix");
}

#[test]
fn a_jwt_goes_signed_or_not() {
    assert_eq!(
        filtered("jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.abc_-9 end", &[]),
        "jwt [removed] end"
    );
    assert_eq!(
        filtered("jwt eyJhbGciOiJub25lIn0.eyJ4IjoxfQ. end", &[]),
        "jwt [removed] end"
    );
}

#[test]
fn bearer_and_authorization_lose_their_value_and_keep_the_scheme() {
    for (text, want) in [
        (
            "Authorization: Bearer abc.def-123",
            "Authorization: Bearer [removed]",
        ),
        ("bearer abc.def-123 sent", "bearer [removed] sent"),
        (
            r#"{"authorization":"token gx123"}"#,
            r#"{"authorization":"token [removed]"}"#,
        ),
        (
            "Authorization: Basic dXNlcjpwYXNz",
            "Authorization: Basic [removed]",
        ),
        ("authorization=abc123", "authorization=[removed]"),
        (
            r#"("authorization", "RemoteAuth AAQ7")"#,
            r#"("authorization", "RemoteAuth [removed]")"#,
        ),
        (
            "authorization failed for the request",
            "authorization failed for the request",
        ),
    ] {
        assert_eq!(filtered(text, &[]), want, "{text}");
    }
}

#[test]
fn a_secret_in_a_query_goes_and_the_rest_of_the_url_stays_readable() {
    assert_eq!(
        filtered(
            "GET https://api.github.com/repos/o/r/actions/runs?per_page=100&access_token=abc123xyz&page=2 200",
            &[]
        ),
        "GET https://api.github.com/repos/o/r/actions/runs?per_page=100&access_token=[removed]&page=2 200"
    );
    assert_eq!(
        filtered(
            "https://results.blob.core.windows.net/actions-results/7/job.log?sv=2023-11-03&se=2026-12-06T10%3A00%3A00Z&sp=r&sig=AbC%2Bd%2F3e%3D",
            &[]
        ),
        "https://results.blob.core.windows.net/actions-results/7/job.log?sv=2023-11-03&se=2026-12-06T10%3A00%3A00Z&sp=r&sig=[removed]"
    );
    assert_eq!(
        filtered(
            "grant_type=refresh&client_secret=s1&refresh_token=t1&password=p1&api_key=k1&signature=g1&key=k2",
            &[]
        ),
        "grant_type=refresh&client_secret=[removed]&refresh_token=[removed]&password=[removed]&api_key=[removed]&signature=[removed]&key=[removed]"
    );
}

#[test]
fn a_secret_named_in_a_field_or_json_goes_and_a_sentence_stays() {
    assert_eq!(
        filtered(r#"x key="abc def" y=1"#, &[]),
        r#"x key="[removed]" y=1"#
    );
    assert_eq!(
        filtered(r#"{"token": "abc", "repo": "o/r"}"#, &[]),
        r#"{"token": "[removed]", "repo": "o/r"}"#
    );
    assert_eq!(
        filtered(r#"{\"secret\":\"a\\\"b\"} tail"#, &[]),
        r#"{\"secret\":\"[removed]\"} tail"#
    );
    assert_eq!(filtered("the key: missing", &[]), "the key: missing");
}

#[test]
fn a_urls_userinfo_goes_and_its_host_stays() {
    for (text, want) in [
        (
            "fetch https://x-access-token:ghs_abc@github.com/o/r.git failed",
            "fetch https://[removed]@github.com/o/r.git failed",
        ),
        (
            "https://user@host.example/path",
            "https://[removed]@host.example/path",
        ),
        ("mail me@host.example", "mail me@host.example"),
        ("https://host.example/a@b", "https://host.example/a@b"),
    ] {
        assert_eq!(filtered(text, &[]), want, "{text}");
    }
}

#[test]
fn a_pem_block_goes_whole_on_one_line_or_many_and_cut_at_either_end() {
    assert_eq!(
        filtered(
            "before\n-----BEGIN RSA PRIVATE KEY-----\nMIIBOgIBAAJBAK\nabc+/=\n-----END RSA PRIVATE KEY-----\nafter",
            &[]
        ),
        "before\n[removed]\n[removed]\n[removed]\n[removed]\nafter"
    );
    assert_eq!(
        filtered(
            "key -----BEGIN PRIVATE KEY----- MIIB AAA -----END PRIVATE KEY----- done",
            &[]
        ),
        "key [removed] done"
    );
    assert_eq!(
        filtered(
            "x\n-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXk\nAAAA\n2026-12-06T10:00:00Z INFO  next",
            &[]
        ),
        "x\n[removed]\n[removed]\n[removed]\n2026-12-06T10:00:00Z INFO  next"
    );
    assert_eq!(
        filtered(
            "b3BlbnNzaC1rZXk\nAAAA\n-----END OPENSSH PRIVATE KEY-----\nafter",
            &[]
        ),
        "[removed]\n[removed]\n[removed]\nafter"
    );
}

#[test]
fn a_run_of_thirty_nine_stays_and_one_of_forty_goes() {
    let key = "Qx7Rt2Lm9Np4Vb6Kc8Hd3Jf5Gs1Wz0Ye7Ua2Ti9O";
    assert_eq!(key.len(), 40);
    assert_eq!(
        filtered(&format!("a {} b", &key[..39]), &[]),
        format!("a {} b", &key[..39])
    );
    assert_eq!(filtered(&format!("a {key} b"), &[]), "a [removed] b");
    assert_eq!(filtered(&format!("a {key}== b"), &[]), "a [removed] b");
    assert_eq!(
        filtered("a Qx7+Rt2/Lm9Np4Vb6Kc8Hd3Jf5Gs1Wz0Ye7Ua2Ti9 b", &[]),
        "a [removed] b"
    );
    // A commit is a run too: accepted.
    assert_eq!(
        filtered("at 446125c0a1b2c3d4e5f60718293a4b5c6d7e8f90.", &[]),
        "at [removed]."
    );
    assert_eq!(filtered(&"a".repeat(40), &[]), REMOVED);
}

#[test]
fn paths_and_hyphenated_names_are_not_runs() {
    for text in [
        "/home/codefusion-runner/state/images/rootfs-aarch64",
        "codefusion-runner-linux-x86-64-cf-4g-docker-ops",
        "/Users/someone/Library/Application_Support/CodeFusion",
        "mac-b--codefusion-cc--runner--cf-2g--self-hosted",
    ] {
        assert!(text.len() >= 40, "{text}");
        assert_eq!(filtered(text, &[]), text);
    }
}

#[test]
fn wrapped_base64_goes_to_its_last_short_line() {
    let blob = STANDARD.encode(vec![0x5au8; 120]);
    let wrapped: Vec<&str> = blob
        .as_bytes()
        .chunks(76)
        .map(|c| std::str::from_utf8(c).expect("ascii"))
        .collect();
    assert!(wrapped.last().expect("last").len() < 40);
    let text = format!("config:\n{}\nnext: 1", wrapped.join("\n"));
    assert_eq!(
        filtered(&text, &[]),
        "config:\n[removed]\n[removed]\n[removed]\nnext: 1"
    );
}

// ---- lines ----

#[test]
fn a_line_of_two_thousand_characters_stays_whole_and_a_longer_one_is_cut_on_a_character() {
    let exact = "é".repeat(LINE_MAX);
    let out = tail_of(&exact, &Held::default(), &lines(1));
    assert_eq!(out.log, exact);
    let longer = "é".repeat(LINE_MAX + 1);
    let out = tail_of(&longer, &Held::default(), &lines(1));
    assert_eq!(out.log.chars().count(), LINE_MAX);
    assert_eq!(out.log, format!("{}\u{2026}", "é".repeat(LINE_MAX - 1)));
}

#[test]
fn a_line_is_cut_after_the_filter_so_a_secret_past_the_cut_is_not_half_shown() {
    let secret = "Late!Secret#Value-1";
    let filler = "word ".repeat((LINE_MAX - 5) / 5);
    let line = format!("{filler}{secret}");
    let out = tail_of(&line, &held(&[secret]), &lines(1));
    assert_eq!(out.log, format!("{filler}[rem\u{2026}"));
    assert!(!out.log.contains("Late"));
}

#[test]
fn one_line_or_five_hundred_and_never_more_than_there_are() {
    let text: String = (0..600).map(|n| format!("line {n}\n")).collect();
    let one = tail_of(&text, &Held::default(), &lines(1));
    assert_eq!(
        (one.log.as_str(), one.lines, one.message().as_str()),
        ("line 599", 1, "1 line")
    );
    let most = tail_of(&text, &Held::default(), &lines(500));
    assert_eq!(most.lines, 500);
    assert!(most.log.starts_with("line 100\nline 101\n"));
    assert!(most.log.ends_with("\nline 599"));
    let few = tail_of("a\nb\n", &Held::default(), &lines(500));
    assert_eq!((few.log.as_str(), few.lines, few.cut), ("a\nb", 2, false));
}

#[test]
fn an_empty_log_gives_no_lines_and_one_without_a_newline_gives_its_line() {
    let empty = tail_of("", &Held::default(), &lines(10));
    assert_eq!(
        (empty.log.as_str(), empty.lines, empty.message().as_str()),
        ("", 0, "0 lines")
    );
    let one = tail_of("only", &Held::default(), &lines(10));
    assert_eq!((one.log.as_str(), one.lines), ("only", 1));
    let blank = tail_of("\n", &Held::default(), &lines(10));
    assert_eq!((blank.log.as_str(), blank.lines), ("", 1));
}

#[test]
fn crlf_ends_lines_and_control_characters_and_bad_bytes_do_not_reach_the_page() {
    let out = tail_of("a\r\nb\x1b[31mred\tok\r\nc\r", &Held::default(), &lines(10));
    assert_eq!(out.log, "a\nb\u{fffd}[31mred\tok\nc");
    let bad = tail(b"ok \xff\xfe bytes\nnext", true, &Held::default(), &lines(10));
    assert_eq!(bad.log, "ok \u{fffd}\u{fffd} bytes\nnext");
}

#[test]
fn the_cap_keeps_the_newest_whole_lines_wherever_it_lands() {
    // Lines of 2-byte characters: the cap lands inside a line and inside a character.
    let line = |n: usize| format!("{n:03} {}", "é".repeat(330));
    let size = line(0).len();
    assert_eq!(size, 664);
    let text: String = (0..500).map(|n| line(n) + "\n").collect();
    let out = tail_of(&text, &Held::default(), &lines(500));
    let fit = (LOG_MAX + 1) / (size + 1);
    assert_eq!(fit, 98);
    assert!(LOG_MAX % (size + 1) != size, "the cap lands inside a line");
    assert_eq!(out.lines, fit);
    assert!(out.cut);
    assert_eq!(out.message(), "98 lines, the newest that fit in 64 KiB");
    assert!(out.log.len() <= LOG_MAX);
    assert!(out.log.len() + 1 + size > LOG_MAX, "one more would not fit");
    assert!(out.log.starts_with(&line(500 - fit)));
    assert!(out.log.ends_with(&line(499)));
}

// ---- edges: the window, a write under way ----

#[test]
fn a_window_that_starts_inside_a_held_value_shows_none_of_it() {
    let value = "Head!Part\nTail#Part";
    let out = tail(
        b"art\nTail#Part rest\nnext line",
        false,
        &held(&[value]),
        &lines(10),
    );
    assert_eq!(out.log, "[removed] rest\nnext line");
}

#[test]
fn a_line_still_being_written_shows_no_start_of_a_held_value() {
    let value = "Probe!Secret#42";
    let out = tail_of("one\n2026 INFO  x token Probe!Se", &held(&[value]), &lines(10));
    assert_eq!(out.log, "one\n2026 INFO  x token [removed]");
    // Too short a piece to tell from a word: it stays.
    let out = tail_of("one\n2026 INFO  x Prob", &held(&[value]), &lines(10));
    assert_eq!(out.log, "one\n2026 INFO  x Prob");
}

// ---- the console asking ----

#[test]
fn contains_is_matched_after_the_filter_so_no_prefix_of_a_secret_tells_anything() {
    let secret = "Probe!Secret#42";
    let with = "a Probe!Secret#42 b\nc d\n";
    let without = "a [removed] b\nc d\n";
    let values = held(&[secret]);
    for end in 1..=secret.len() {
        let args = Args {
            lines: 500,
            contains: Some(secret[..end].to_string()),
        };
        assert_eq!(
            tail_of(with, &values, &args),
            tail_of(without, &Held::default(), &args),
            "asking for {:?}",
            &secret[..end]
        );
    }
}

#[test]
fn contains_removed_shows_where_something_went_and_nothing_of_it() {
    let args = Args {
        lines: 500,
        contains: Some(REMOVED.into()),
    };
    let out = tail_of(
        "a Probe!Secret#42 b\nc d\ne ghs_abcdef f\n",
        &held(&["Probe!Secret#42"]),
        &args,
    );
    assert_eq!(out.log, "a [removed] b\ne [removed] f");
}

#[test]
fn bad_arguments_are_refused_with_a_sentence() {
    let lines_wrong = "`lines` is not a whole number from 1 to 500";
    let contains_wrong = "`contains` is not a text of at most 100 characters";
    for (args, why) in [
        (None, "the command has no arguments"),
        (Some(json!([1])), "the command has no arguments"),
        (Some(json!({})), lines_wrong),
        (Some(json!({"lines": 0})), lines_wrong),
        (Some(json!({"lines": 501})), lines_wrong),
        (Some(json!({"lines": -1})), lines_wrong),
        (Some(json!({"lines": 5.5})), lines_wrong),
        (Some(json!({"lines": "5"})), lines_wrong),
        (Some(json!({"lines": null})), lines_wrong),
        (
            Some(json!({"lines": 5, "contains": "x".repeat(101)})),
            contains_wrong,
        ),
        (
            Some(json!({"lines": 5, "contains": "😀".repeat(51)})),
            contains_wrong,
        ),
        (Some(json!({"lines": 5, "contains": 7})), contains_wrong),
        (Some(json!({"lines": 5, "contains": ["a"]})), contains_wrong),
    ] {
        assert_eq!(Args::from_args(args.as_ref()), Err(why.to_string()), "{args:?}");
    }
    for (args, want) in [
        (json!({"lines": 1}), lines(1)),
        (json!({"lines": 500}), lines(500)),
        (json!({"lines": 5, "contains": null}), lines(5)),
        (json!({"lines": 5, "contains": ""}), lines(5)),
        (
            json!({"lines": 5, "contains": "x".repeat(100)}),
            Args {
                lines: 5,
                contains: Some("x".repeat(100)),
            },
        ),
        // No path, no file: only the two arguments are read.
        (
            json!({"lines": 5, "path": "/etc/passwd", "file": "../config.json"}),
            lines(5),
        ),
    ] {
        assert_eq!(Args::from_args(Some(&args)), Ok(want), "{args}");
    }
}

// ---- the file ----

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().expect("folder")).expect("folder");
    std::fs::write(path, bytes).expect("write");
}

#[test]
fn a_missing_log_or_one_that_is_not_a_plain_file_is_a_sentence() {
    let state = tempfile::tempdir().expect("state");
    let log = log_file(state.path());
    assert_eq!(
        run(&log, &Held::default(), &lines(5)),
        Err("runner.log is not there".into())
    );
    std::fs::create_dir_all(&log).expect("a folder in its place");
    assert_eq!(
        run(&log, &Held::default(), &lines(5)),
        Err("runner.log is not a plain file; it is not read".into())
    );
    std::fs::remove_dir(&log).expect("gone");
    let made = std::process::Command::new("mkfifo")
        .arg(&log)
        .status()
        .expect("mkfifo");
    assert!(made.success());
    // A pipe would hold a read up forever: it is refused at once.
    let (said, heard) = std::sync::mpsc::channel();
    std::thread::spawn(move || said.send(run(&log, &Held::default(), &lines(5))));
    assert_eq!(
        heard
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("refused at once, not held up"),
        Err("runner.log is not a plain file; it is not read".into())
    );
}

#[test]
fn a_log_that_cannot_be_read_is_a_sentence() {
    use std::os::unix::fs::PermissionsExt as _;
    let state = tempfile::tempdir().expect("state");
    let log = log_file(state.path());
    write(&log, b"line\n");
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    if std::fs::File::open(&log).is_ok() {
        // Root reads it anyway: nothing to see here.
        return;
    }
    let said = run(&log, &Held::default(), &lines(5)).expect_err("refused");
    assert!(said.starts_with("runner.log could not be read: "), "{said}");
}

#[test]
fn a_link_out_of_the_logs_folder_is_not_followed_and_one_inside_it_is() {
    let state = tempfile::tempdir().expect("state");
    let outside = state.path().join("config.json");
    write(&outside, b"{\"secret\": 1}\n");
    let log = log_file(state.path());
    std::fs::create_dir_all(log.parent().expect("logs")).expect("logs");
    std::os::unix::fs::symlink(&outside, &log).expect("link");
    assert_eq!(
        run(&log, &Held::default(), &lines(5)),
        Err("runner.log leads out of its folder; it is not read".into())
    );
    std::fs::remove_file(&log).expect("unlinked");
    let beside = log.with_file_name("runner.log.1");
    write(&beside, b"rolled\n");
    std::os::unix::fs::symlink(&beside, &log).expect("link");
    assert_eq!(
        run(&log, &Held::default(), &lines(5)).map(|t| t.log),
        Ok("rolled".into())
    );
}

#[test]
fn a_log_over_a_megabyte_is_read_from_its_last_megabyte_and_its_cut_line_and_character_are_dropped() {
    let state = tempfile::tempdir().expect("state");
    let log = log_file(state.path());
    // OLDEST, then a line of 2-byte characters across the window's start, cut in the middle of one, then the rest.
    let head = "OLDEST line\n".repeat(200_000);
    let straddle = format!("S{}\n", "é".repeat(100));
    let wanted_after = usize::try_from(WINDOW).expect("window") + 2 + 2 * 10 - straddle.len();
    let mut after = String::new();
    let mut n = 0;
    while after.len() + 12 <= wanted_after {
        let _ = writeln!(after, "line {n:06}");
        n += 1;
    }
    after.push_str(&"x".repeat(wanted_after - after.len() - 1));
    after.push('\n');
    let text = format!("{head}{straddle}{after}");
    write(&log, text.as_bytes());
    let start = text.len() - usize::try_from(WINDOW).expect("window");
    assert!(
        !text.is_char_boundary(start),
        "the window starts inside a character"
    );

    let (window, whole) = read_window(&log).expect("read");
    assert_eq!(window.len(), usize::try_from(WINDOW).expect("window"));
    assert!(!whole);
    let out = run(&log, &Held::default(), &lines(500)).expect("read");
    assert_eq!(out.lines, 500);
    assert!(!out.log.contains('\u{fffd}'), "nothing of the cut character");
    assert!(
        !out.log.contains('é') && !out.log.contains('S'),
        "nothing of the cut line"
    );
    // The file is not read whole: the oldest lines are past the window.
    let oldest = run(
        &log,
        &Held::default(),
        &Args {
            lines: 500,
            contains: Some("OLDEST".into()),
        },
    )
    .expect("read");
    assert_eq!(oldest.lines, 0);
    let first = run(
        &log,
        &Held::default(),
        &Args {
            lines: 500,
            contains: Some("line 000000".into()),
        },
    )
    .expect("read");
    assert_eq!(
        first.log, "line 000000",
        "the first whole line of the window is there"
    );
}

#[test]
fn a_window_that_starts_on_a_line_keeps_that_line() {
    let state = tempfile::tempdir().expect("state");
    let log = log_file(state.path());
    let window = usize::try_from(WINDOW).expect("window");
    let text = format!("{}\n{}\n", "o".repeat(99), "k".repeat(window - 1));
    write(&log, text.as_bytes());
    let (bytes, whole) = read_window(&log).expect("read");
    assert!(whole);
    assert_eq!(bytes.len(), window);
    let out = run(&log, &Held::default(), &lines(5)).expect("read");
    assert_eq!(out.lines, 1);
}

// ---- a page of the Runner's own log ----

/// Writes events as the service does, through its own logger, and returns the file's text.
fn runner_page(path: &Path, events: impl FnOnce()) -> String {
    tracing::subscriber::with_default(cf_daemon::Lines::new(path, cf_daemon::ROLL_AT), events);
    std::fs::read_to_string(path).expect("log")
}

#[test]
fn a_page_of_the_runners_log_comes_through_unchanged_but_for_its_secrets() {
    let state = tempfile::tempdir().expect("state");
    let log = log_file(state.path());
    let console_token = "cfr_Zx9Qw8Er7Ty6Ui5Op4As3Df2Gh1Jk0LmNbVcXz9Qw8";
    let installation = "ghs_16C7e42F292c6912E7710c838347Ae178B4a";
    let jit = URL_SAFE_NO_PAD.encode(br#"{".runner":"eyJhZ2VudElkIjo3fQ","name":"mac-b-j1"}"#);
    let held_values = held(&[console_token, installation, &jit]);
    let text = runner_page(&log, || {
        tracing::info!(runner = %"mac-b-j1", job = %"build", result = %"succeeded", "job completed");
        tracing::info!(offered = 2, open = false, reason = %"memory", why = ?Some("needs 4 GiB, 3.2 GiB free"), "jobs offered; no free slot");
        tracing::warn!(runner = %"mac-b-j2", error = %"GitHub answered 502 Bad Gateway at https://api.github.com/repos/codefusion-cc/runner/actions/runners/registration-token", "could not register an Actions runner");
        tracing::info!(runner = %"tr-01hx3k9q", size = "cf-4g", repo = %"codefusion-cc/runner", "a test run's machine starts");
        tracing::info!(id = %"cmd_01HX3K9Q2M", kind = %"log-tail", "a command of the console");
        tracing::info!(scale_set = %"mac-b--codefusion-cc--runner--cf-2g", id = 7, run = 13_042_778_123u64, "a scale set is served");
        tracing::warn!(error = %"error sending request for url (https://console.codefusion.cc/agent/runners/report): operation timed out", waiting = 3, "the console could not be told");
        tracing::info!(job = %"mac-b-j3", memory_bytes = 4_294_967_296u64, waited = ?std::time::Duration::from_millis(1500), "a machine of the Runner's own is up; its work starts");
        tracing::info!(path = %"/Users/someone/Library/Application Support/CodeFusion Runner/images/0.12.3/rootfs.img", "image installed");
        tracing::info!(commit = %"446125c0a1b2c3d4e5f60718293a4b5c6d7e8f90", "an update is built");
        // Secrets the Runner should never log, logged anyway.
        tracing::warn!(error = %format!("GET https://api.github.com/installation/repositories?access_token={installation}&page=2"), "a call failed");
        tracing::warn!(token = %console_token, "the console's token, by mistake");
        tracing::warn!(jit = %format!("{} {}", &jit[..30], &jit[30..]), "a JIT configuration, broken by a space");
        tracing::warn!(header = ?format!("Authorization: Bearer {installation}"), "a header");
    });
    let out = run(&log, &held_values, &lines(500)).expect("read");
    let expected: Vec<String> = text
        .lines()
        .map(|line| {
            line.replace(&format!("access_token={installation}"), "access_token=[removed]")
                .replace(console_token, REMOVED)
                .replace(&format!("{} {}", &jit[..30], &jit[30..]), REMOVED)
                .replace(&format!("Bearer {installation}"), "Bearer [removed]")
                .replace("446125c0a1b2c3d4e5f60718293a4b5c6d7e8f90", REMOVED)
        })
        .collect();
    assert_eq!(out.log, expected.join("\n"));
    assert_eq!(out.lines, 14);
    // The ordinary lines are as written.
    for (got, written) in out.log.lines().zip(text.lines()).take(9) {
        assert_eq!(got, written);
    }
    for secret in [console_token, installation, &jit[..30], &jit[30..]] {
        assert!(!out.log.contains(secret), "{secret}");
    }
}

// ---- for any text ----

fn secret_strategy(newlines: bool) -> impl Strategy<Value = String> {
    // No `[`, `]`, `…` or U+FFFD: those make up what the filter and the line cut write themselves. No backslash: a
    // value with `\n` written out is looked for as written, not joined.
    let alphabet = if newlines {
        "[a-zA-Z0-9!#$%&()*+,./:;<=>?@^_{|}~ é漢\n-]"
    } else {
        "[a-zA-Z0-9!#$%&()*+,./:;<=>?@^_{|}~ é漢-]"
    };
    proptest::string::string_regex(&format!("{alphabet}{{8,40}}"))
        .expect("regex")
        .prop_filter("not blank", |s| s.trim().chars().count() >= HELD_MIN)
}

fn placed(lines: &[String], secrets: &[String], spots: &[(usize, usize)]) -> String {
    let mut lines = lines.to_vec();
    let count = lines.len();
    for (secret, (line, at)) in secrets.iter().zip(spots) {
        let line = &mut lines[line % count];
        let mut cut = at % (line.len() + 1);
        while !line.is_char_boundary(cut) {
            cut -= 1;
        }
        line.insert_str(cut, secret);
    }
    lines.join("\n")
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn no_held_secret_comes_back_and_the_answer_is_utf8_within_the_cap(
        lines in prop::collection::vec(".{0,200}", 1..40),
        secrets in prop::collection::vec(secret_strategy(true), 1..5),
        spots in prop::collection::vec((any::<usize>(), any::<usize>()), 5),
        wanted in 1usize..=500,
    ) {
        let text = placed(&lines, &secrets, &spots);
        let values = Held::new(secrets.clone());
        let out = tail(text.as_bytes(), true, &values, &Args { lines: wanted, contains: None });
        prop_assert!(out.log.len() <= LOG_MAX);
        prop_assert!(std::str::from_utf8(out.log.as_bytes()).is_ok());
        prop_assert!(out.lines <= wanted);
        for secret in &secrets {
            prop_assert!(!out.log.contains(secret.as_str()), "{secret:?} in {:?}", out.log);
        }
    }

    #[test]
    fn no_held_secret_comes_back_whatever_contains_asks(
        lines in prop::collection::vec(".{0,200}", 1..40),
        secrets in prop::collection::vec(secret_strategy(false), 1..5),
        spots in prop::collection::vec((any::<usize>(), any::<usize>()), 5),
        probe in 0usize..40,
    ) {
        let text = placed(&lines, &secrets, &spots);
        let values = Held::new(secrets.clone());
        let first = &secrets[0];
        let end = (probe % first.len()).max(1);
        let mut end = end;
        while !first.is_char_boundary(end) {
            end += 1;
        }
        let args = Args { lines: 500, contains: Some(first[..end].to_string()) };
        let out = tail(text.as_bytes(), true, &values, &args);
        for secret in &secrets {
            prop_assert!(!out.log.contains(secret.as_str()), "{secret:?} in {:?}", out.log);
        }
    }

    #[test]
    fn a_held_secret_split_over_two_lines_does_not_come_back_joined(
        before in "[a-z ]{0,30}",
        after in "[a-z ]{0,30}",
        secret in secret_strategy(false),
        cut in 1usize..40,
    ) {
        let mut cut = cut % secret.len();
        while !secret.is_char_boundary(cut) {
            cut += 1;
        }
        prop_assume!(cut > 0 && cut < secret.len());
        let text = format!("{before}{}\n{}{after}", &secret[..cut], &secret[cut..]);
        let out = tail(text.as_bytes(), true, &Held::new([secret.clone()]), &lines(500));
        let joined = out.log.replace('\n', "");
        prop_assert!(!joined.contains(secret.as_str()), "{secret:?} in {:?}", out.log);
    }

    #[test]
    fn any_bytes_give_utf8_within_the_cap(bytes in prop::collection::vec(any::<u8>(), 0..4096), whole in any::<bool>()) {
        let out = tail(&bytes, whole, &Held::default(), &lines(500));
        prop_assert!(out.log.len() <= LOG_MAX);
        prop_assert!(out.log.lines().all(|line| line.chars().count() <= LINE_MAX));
        prop_assert!(!out.log.chars().any(|c| c.is_control() && c != '\t' && c != '\n'));
    }
}

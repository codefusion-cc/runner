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

#[test]
fn the_half_of_a_value_that_starts_with_a_space_goes_at_the_start_of_its_line() {
    // Found by the property below on CI: 9 bytes, of which 7 are not spaces, cut after `é`. The second half, 5 bytes,
    // starts with the value's own space.
    let value = "a é 0^ 0";
    let out = tail_of("a é\n 0^ 0", &held(&[value]), &lines(10));
    assert_eq!(out.log, "a é\n[removed]");
}

#[test]
fn a_half_with_a_space_or_tab_at_its_edge_goes_whatever_whitespace_its_line_has() {
    let value = "a é 0^ 0";
    for (text, expected) in [
        // A CRLF line end.
        ("a é\r\n 0^ 0", "a é\n[removed]"),
        // The first half ends with the value's own space.
        ("x a é \n0^ 0 y", "x [removed]\n0^ 0 y"),
        // An indent before the second half, which starts with a space.
        ("a é\n    0^ 0", "a é\n   [removed]"),
    ] {
        assert_eq!(
            tail_of(text, &held(&[value]), &lines(10)).log,
            expected,
            "{text:?}"
        );
    }
    let tabs = "a\té\t0^\t0";
    assert_eq!(
        tail_of("a\té\n\t0^\t0", &held(&[tabs]), &lines(10)).log,
        "a\té\n[removed]"
    );
}

#[test]
fn a_line_still_being_written_shows_no_start_of_a_held_value_in_json() {
    // 10 bytes, 11 in JSON: the 7 at the line's end are the start of its JSON, not of the value.
    let value = r#"abcde"fghi"#;
    let out = tail_of(
        "one\n2026 WARN  x body={\"note\":\"abcde\\\"",
        &held(&[value]),
        &lines(10),
    );
    assert_eq!(out.log, "one\n2026 WARN  x body={\"note\":\"[removed]");
}

#[test]
fn a_line_still_being_written_shows_no_start_of_a_held_value_with_plus_for_its_spaces() {
    let out = tail_of(
        "one\nGET https://h.example/f?q=my+pass",
        &held(&["my pass word!"]),
        &lines(10),
    );
    assert_eq!(out.log, "one\nGET https://h.example/f?q=[removed]");
}

#[test]
fn a_line_still_being_written_shows_no_start_of_a_held_value_url_encoded() {
    // `p@ss/w`: 6 bytes of 12 once decoded.
    let out = tail_of(
        "one\nGET https://h.example/cb?state=p%40ss%2Fw",
        &held(&["p@ss/w0rd+=!"]),
        &lines(10),
    );
    assert_eq!(out.log, "one\nGET https://h.example/cb?state=[removed]");
}

#[test]
fn a_line_still_being_written_shows_no_start_of_a_held_value_in_base64() {
    let value = "Qx7Rt2Lp";
    let encoded = STANDARD_NO_PAD.encode(value);
    let out = tail_of(
        &format!("one\nblob {}", &encoded[..7]),
        &held(&[value]),
        &lines(10),
    );
    assert_eq!(out.log, "one\nblob [removed]");
}

#[test]
fn a_line_still_being_written_shows_no_start_of_a_held_value_cut_inside_a_character() {
    // The read ended inside `é`: the byte it has of it becomes U+FFFD, and the 7 before it are the value's start.
    let out = tail(
        b"one\n2026 INFO  x token Probe!S\xc3",
        true,
        &held(&["Probe!S\u{e9}#42"]),
        &lines(10),
    );
    assert_eq!(out.log, "one\n2026 INFO  x token [removed]\u{fffd}");
}

/// Every byte of `value` as `%XX`.
fn url_encoded(value: &str) -> String {
    value.bytes().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "%{byte:02X}");
        text
    })
}

#[test]
fn a_held_value_url_encoded_and_cut_inside_an_escape_loses_its_longer_piece() {
    // 14 bytes, cut inside the escape of the eighth: 7 whole bytes before it, 6 after, neither 8.
    let value = "Qx7Rt2LpZk9Wm3";
    let encoded = url_encoded(value);
    for (cut, expected) in [
        (7 * 3 + 2, "x [removed]%7\n0[removed] y"),
        (7 * 3 + 1, "x [removed]%\n70[removed] y"),
    ] {
        let text = format!("x {}\n{} y", &encoded[..cut], &encoded[cut..]);
        assert_eq!(
            tail_of(&text, &held(&[value]), &lines(10)).log,
            expected,
            "{text:?}"
        );
    }
}

#[test]
fn a_line_still_being_written_shows_no_start_of_a_held_value_url_encoded_up_to_inside_an_escape() {
    // `p@ss/w`, 6 bytes of 12 once decoded, then the first half of the escape of `0`.
    let out = tail_of(
        "one\nGET https://h.example/cb?state=p%40ss%2Fw%3",
        &held(&["p@ss/w0rd+=!"]),
        &lines(10),
    );
    assert_eq!(out.log, "one\nGET https://h.example/cb?state=[removed]%3");
}

#[test]
fn a_piece_beside_a_control_character_or_a_unicode_space_at_a_lines_edge_goes() {
    // 12 bytes cut 7 and 5, then 6 and 6: what is beside each piece at the edge shows on the console as a blank or as
    // U+FFFD, as whitespace and a character cut in two do.
    let value = "abcdefghijkl";
    for edge in [
        "\u{b}", "\u{1b}", "\0", "\u{7f}", "\u{85}", "\u{a0}", "\u{2028}", "\u{3000}", "\u{fffd}",
    ] {
        let shown = if edge.chars().all(char::is_control) {
            "\u{fffd}"
        } else {
            edge
        };
        let out = tail_of(&format!("x abcdefg{edge}\nhijkl y"), &held(&[value]), &lines(10));
        assert_eq!(out.log, format!("x [removed]{shown}\nhijkl y"), "{edge:?}");
        let out = tail_of(&format!("x abcdef\n{edge}ghijkl y"), &held(&[value]), &lines(10));
        assert_eq!(out.log, format!("x [removed]\n{shown}[removed] y"), "{edge:?}");
    }
}

#[test]
fn a_value_cut_at_its_own_line_break_loses_its_longer_piece() {
    // 9 bytes, the fifth a line break, with the next line indented or the line before ending in a space: no 8 of
    // them are in a row, and fewer than 8 are not whitespace. The longer piece is the one with the line break.
    let value = "a \u{e9}\n0^ 0";
    let out = tail_of("x a \u{e9}\n  0^ 0 y", &held(&[value]), &lines(10));
    assert_eq!(out.log, "x [removed]\n  0^ 0 y");
    let value = "0^ 0\na \u{e9}";
    let out = tail_of("x 0^ 0 \na \u{e9} y", &held(&[value]), &lines(10));
    assert_eq!(out.log, "x 0^ 0 \n[removed] y");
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
        let (first, second) = secret.split_at(cut);
        let text = format!("{before}{first}\n{second}{after}");
        let out = tail(text.as_bytes(), true, &Held::new([secret.clone()]), &lines(500));
        let joined = out.log.replace('\n', "");
        prop_assert!(!joined.contains(secret.as_str()), "{secret:?} in {:?}", out.log);
        // A piece at a line's edge goes when it is at least half the value or 6 bytes long, and at least 4; one of 8
        // or more goes wherever it is. The longer piece is always one of these.
        let least = secret.len().div_ceil(2).clamp(4, 6);
        let (one, two) = out.log.split_once('\n').expect("two lines");
        // Nothing of the piece stays: what is left beside it is what was there before or after it, or part of that.
        if first.len() >= least {
            let left = one.strip_suffix(REMOVED);
            prop_assert!(left.is_some_and(|left| before.starts_with(left)), "{first:?} of {secret:?} in {:?}", out.log);
        }
        if second.len() >= least {
            let left = two.strip_prefix(REMOVED);
            prop_assert!(left.is_some_and(|left| after.ends_with(left)), "{second:?} of {secret:?} in {:?}", out.log);
        }
    }

    #[test]
    fn any_bytes_give_utf8_within_the_cap(bytes in prop::collection::vec(any::<u8>(), 0..4096), whole in any::<bool>()) {
        let out = tail(&bytes, whole, &Held::default(), &lines(500));
        prop_assert!(out.log.len() <= LOG_MAX);
        prop_assert!(out.log.lines().all(|line| line.chars().count() <= LINE_MAX));
        prop_assert!(!out.log.chars().any(|c| c.is_control() && c != '\t' && c != '\n'));
    }
}

// ---- found in review: pieces of held values, encodings, shapes, time and copies ----

/// Every run of 8 bytes of `secret` that is in `text`.
fn pieces_in(text: &str, secret: &str) -> Vec<String> {
    secret
        .as_bytes()
        .windows(HELD_MIN)
        .filter(|piece| text.as_bytes().windows(HELD_MIN).any(|w| w == *piece))
        .map(|piece| String::from_utf8_lossy(piece).into_owned())
        .collect()
}

#[test]
fn a_held_value_split_over_two_log_lines_leaves_no_piece_of_eight_after_the_second_ones_prefix() {
    let secret = "Qx7Rt2Lp9Zk4Wm8Nv3Bc6Hy1Js5Df0Ga";
    let line = |n: u8, rest: &str| format!("2026-12-05T10:00:0{n}Z WARN  cf_daemon::service {rest}");
    for cut in [5, 20, 26] {
        let text = format!(
            "{}\n{}",
            line(1, &format!("the body said {}", &secret[..cut])),
            line(2, &format!("{} and more", &secret[cut..]))
        );
        let out = filtered(&text, &[secret]);
        assert_eq!(
            pieces_in(&out, secret),
            Vec::<String>::new(),
            "cut at {cut}: {out}"
        );
        assert!(
            out.contains("2026-12-05T10:00:02Z WARN  cf_daemon::service "),
            "{out}"
        );
        assert!(out.ends_with(" and more"), "{out}");
    }
    // Cut at 20: both halves are 8 or more, each goes where it is.
    let text = format!(
        "{}\n{}",
        line(1, &format!("a {}", &secret[..20])),
        line(2, &format!("{} b", &secret[20..]))
    );
    assert_eq!(
        filtered(&text, &[secret]),
        format!("{}\n{}", line(1, "a [removed]"), line(2, "[removed] b"))
    );
}

#[test]
fn a_held_value_cut_short_inside_a_line_leaves_no_piece_of_eight() {
    let secret = "Qx7Rt2Lp9Zk4Wm8Nv3Bc6Hy1Js5Df0Ga";
    assert_eq!(
        filtered(&format!("error=\"{}…\" more", &secret[..20]), &[secret]),
        "error=\"[removed]…\" more"
    );
    assert_eq!(
        filtered(&format!("x {} y", &secret[7..15]), &[secret]),
        "x [removed] y"
    );
    // Seven characters of it are not looked for: a piece of a common word would be taken for one.
    assert_eq!(
        filtered(&format!("x {} y", &secret[7..14]), &[secret]),
        format!("x {} y", &secret[7..14])
    );
}

#[test]
fn a_secret_percent_encoded_twice_or_three_times_goes_and_the_url_stays() {
    let value = "p@ss/w0rd+=!";
    for encoded in [
        "p%2540ss%252Fw0rd%252B%253D%2521",
        "p%252540ss%25252Fw0rd%25252B%25253D%252521",
    ] {
        assert_eq!(
            filtered(
                &format!("GET https://h.example/cb?next={encoded}&x=1 200"),
                &[value]
            ),
            "GET https://h.example/cb?next=[removed]&x=1 200",
            "{encoded}"
        );
    }
    // A token nobody holds, its shape known only once decoded twice.
    assert_eq!(
        filtered(
            "GET https://h.example/login?next=%252Fcb%253Faccess_token%253Dabc123secret%2526x%253D1 302",
            &[]
        ),
        "GET https://h.example/login?next=%252Fcb%253Faccess_token%253D[removed]%2526x%253D1 302"
    );
}

#[test]
fn a_quoted_bearer_value_goes_and_its_scheme_stays() {
    assert_eq!(
        filtered(r#"Authorization: Bearer "abcdefgh123zzz" sent"#, &[]),
        r#"Authorization: Bearer "[removed]" sent"#
    );
    assert_eq!(filtered("bearer 'qwertyuiop1' x", &[]), "bearer '[removed]' x");
    assert_eq!(
        filtered(r#"header=\"Bearer \"abcdefgh123\"\" x"#, &[]),
        r#"header=\"Bearer \"[removed]\"\" x"#
    );
}

#[test]
fn a_token_with_dashes_is_not_taken_for_words() {
    for token in [
        "zzqb-123456789012-1234567890123-AbCdEfGhIjKlMnOpQrStUvWx",
        "a8f3k2j9x7q1w2e3r4t5-y6u7i8o9p0a8f3k2j9x7",
        "Kq3vZ_w8YtPm-2LxR9nB4cDf_7GhJ1sQ0eUaWiOk3",
    ] {
        assert!(token.len() >= 40, "{token}");
        assert_eq!(filtered(&format!("t {token} u"), &[]), "t [removed] u", "{token}");
    }
    // Still words.
    for text in [
        "/Users/someone/Library/Application_Support/CodeFusionRunner/images",
        "refs/heads/feat/log-tail-command-and-its-review",
        "mac-b--codefusion-cc--runner-pro--cf-2g--docker",
        "x86_64-apple-darwin/release/build/codefusion-runner",
    ] {
        assert!(text.len() >= 40, "{text}");
        assert_eq!(filtered(text, &[]), text);
    }
}

#[test]
fn a_registration_token_nobody_holds_goes_by_its_shape_and_ids_stay() {
    assert_eq!(
        filtered("registration token AABF3JGZDX3P5PMEXLND6TS6FCWO6 expired", &[]),
        "registration token [removed] expired"
    );
    assert_eq!(
        filtered(
            r#"{"token":"AABF3JGZDX3P5PMEXLND6TS6FCWO6","expires_at":"2026-12-05T11:00:00Z"}"#,
            &[]
        ),
        r#"{"token":"[removed]","expires_at":"2026-12-05T11:00:00Z"}"#
    );
    for text in [
        "id=cmd_01HX3K9Q2M8ZP4T6V0B7N5C3D1 kind=log-tail",
        "REGISTRATIONTOKENSAREUPPERCASE stays: no digit",
        "run 13042778123 of job 33042778123456789012345678",
    ] {
        assert_eq!(filtered(text, &[]), text);
    }
}

#[test]
fn a_header_named_like_a_secret_loses_its_value() {
    assert_eq!(
        filtered("sent X-Api-Key: sk1abc23def and more", &[]),
        "sent X-Api-Key: [removed] and more"
    );
    assert_eq!(
        filtered("PRIVATE-TOKEN: glpat12345", &[]),
        "PRIVATE-TOKEN: [removed]"
    );
    for text in ["the key: missing", "the token: expired, asked again"] {
        assert_eq!(filtered(text, &[]), text);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// However a held value is cut over two of the logger's lines, cut short, or both, no 8 bytes of it in a row come
    /// back.
    #[test]
    fn no_piece_of_eight_of_a_held_value_comes_back_however_it_is_cut(
        secret in "[a-zA-Z0-9_+/=-]{12,64}",
        cut in 0usize..64,
        keep in 0usize..64,
        before in "[a-z ]{0,20}",
        after in "[a-z ]{0,20}",
        prefixed in any::<bool>(),
    ) {
        let cut = cut % (secret.len() + 1);
        let keep = cut + keep % (secret.len() - cut + 1);
        let prefix = if prefixed { "2026-12-05T10:00:01Z INFO  cf_daemon::machines " } else { "" };
        let text = format!(
            "2026-12-05T10:00:00Z WARN  cf_daemon::service {before}{}\n{prefix}{}{after}",
            &secret[..cut],
            &secret[cut..keep]
        );
        let out = tail(text.as_bytes(), true, &Held::new([secret.clone()]), &lines(500));
        prop_assert_eq!(pieces_in(&out.log, &secret), Vec::<String>::new(), "{}", out.log);
    }

    /// A short value of spaces, tabs and characters of several bytes, whose bytes that are not whitespace may be fewer
    /// than 8 (so the text joined without whitespace does not find it), cut in two on a character: each piece at
    /// least the edge minimum long goes from its line's edge, with whitespace beside the break, a CRLF, and the window
    /// starting or ending on the piece. The general strategies above seldom make such a value.
    #[test]
    fn a_short_value_with_spaces_cut_in_two_loses_each_long_enough_piece(
        secret in "[a0^é漢 \t]{8,14}",
        cut in 1usize..64,
        before in "[a-z ]{0,6}",
        after in "[a-z ]{0,6}",
        space_before in prop::sample::select(vec!["", " ", "\t", "  ", "\u{b}", "\u{a0}", "\u{2028}", "\u{fffd}", " \u{fffd}"]),
        space_after in prop::sample::select(vec!["", " ", "\t", "  ", "\u{b}", "\u{a0}", "\u{2028}", "\u{fffd}", " \u{fffd}"]),
        crlf in any::<bool>(),
        whole in any::<bool>(),
    ) {
        // A cut on a character, neither at the start nor at the end.
        let mut cut = 1 + cut % (secret.len() - 1);
        while !secret.is_char_boundary(cut) {
            cut -= 1;
        }
        if cut == 0 {
            cut = secret.chars().next().map_or(1, char::len_utf8);
        }
        let (first, second) = secret.split_at(cut);
        let line_end = if crlf { "\r\n" } else { "\n" };
        // Not whole: the window starts inside the first line, which is dropped, and the second is its first.
        let text = format!("{before}{first}{space_before}{line_end}{space_after}{second}{after}");
        let out = tail(text.as_bytes(), whole, &Held::new([secret.clone()]), &lines(500));
        let least = secret.len().div_ceil(2).clamp(4, 6);
        let got: Vec<&str> = out.log.split('\n').collect();
        prop_assert_eq!(got.len(), if whole { 2 } else { 1 }, "{:?}", out.log);
        prop_assert!(!out.log.replace('\n', "").contains(secret.as_str()), "{secret:?} in {:?}", out.log);
        // What the console shows as a blank or as U+FFFD at the edge.
        let blank = |c: char| c.is_whitespace() || c == '\u{fffd}';
        // Nothing of the piece stays: what is left beside it is what was there before or after it, or part of that.
        if whole && first.len() >= least {
            let left = got[0].trim_end_matches(blank).strip_suffix(REMOVED);
            prop_assert!(left.is_some_and(|left| before.starts_with(left)), "{first:?} of {secret:?} in {:?}", out.log);
        }
        if second.len() >= least {
            let left = got[got.len() - 1].trim_start_matches(blank).strip_prefix(REMOVED);
            prop_assert!(left.is_some_and(|left| after.ends_with(left)), "{second:?} of {secret:?} in {:?}", out.log);
        }
    }

    /// A held value with every byte as `%XX`, cut anywhere, inside an escape too, with a CRLF or not: each side's
    /// whole bytes, when at least the edge minimum of the value, go from the edge of their line; what is left of an
    /// escape cut in two (half a byte) may stay beside them.
    #[test]
    fn a_held_value_url_encoded_and_cut_anywhere_loses_each_long_enough_piece(
        secret in "[a-zA-Z0-9!#$&()*+,./:;<=>?@^_{|}~ é漢-]{8,14}",
        cut in 1usize..200,
        crlf in any::<bool>(),
    ) {
        let encoded = url_encoded(&secret);
        let cut = cut % (encoded.len() - 1) + 1;
        let (first, second) = encoded.split_at(cut);
        let line_end = if crlf { "\r\n" } else { "\n" };
        let text = format!("x {first}{line_end}{second} y");
        let out = tail(text.as_bytes(), true, &Held::new([secret.clone()]), &lines(500));
        let least = secret.len().div_ceil(2).clamp(4, 6);
        let (one, two) = out.log.split_once('\n').expect("two lines");
        let (left, right) = (&first[first.len() / 3 * 3..], &second[..second.len() % 3]);
        // At most what is left of the cut escape stays beside each piece.
        if first.len() / 3 >= least {
            let stays = one.strip_prefix("x ").and_then(|one| one.strip_prefix(REMOVED));
            prop_assert!(stays.is_some_and(|stays| left.ends_with(stays)), "{one:?} of {text:?}");
        }
        if second.len() / 3 >= least {
            let stays = two.strip_suffix(" y").and_then(|two| two.strip_suffix(REMOVED));
            prop_assert!(stays.is_some_and(|stays| right.starts_with(stays)), "{two:?} of {text:?}");
        }
    }

    /// The start of a held value's form at a line's end (a line still being written), or its end at a line's start,
    /// goes when it is at least the edge minimum of that form long: as written, JSON- and debug-escaped, every byte
    /// URL-encoded (the minimum is then the value's, as decoded), and base64 at each alignment in both alphabets.
    #[test]
    fn a_piece_of_any_form_of_a_held_value_at_a_lines_edge_goes(
        secret in "[a-zA-Z0-9!#$%&()*+,./:;<=>?@^_{|}~ é漢\t\"\\\\-]{8,20}",
        form in 0usize..6,
        length in 0usize..4,
        skip in 0usize..3,
        at_end in any::<bool>(),
    ) {
        let least = |n: usize| n.div_ceil(2).clamp(4, 6);
        let pick = length;
        let length = |n: usize| least(n) + pick % (n.min(8) - least(n));
        let piece = match form {
            0..=2 => {
                let quoted = match form {
                    0 => format!("\"{secret}\""),
                    1 => serde_json::to_string(&secret).expect("json"),
                    _ => format!("{secret:?}"),
                };
                let written = &quoted[1..quoted.len() - 1];
                let n = written.len();
                // Text is cut on a character: the lengths that do so.
                let on_character: Vec<usize> = (least(n)..n.min(8))
                    .filter(|&k| written.is_char_boundary(if at_end { k } else { n - k }))
                    .collect();
                // None: a piece of this form at a line's edge is 8 bytes or more, and goes wherever it is.
                let Some(&k) = on_character.get(pick % on_character.len().max(1)) else {
                    return Ok(());
                };
                if at_end { written[..k].to_string() } else { written[n - k..].to_string() }
            }
            3 => {
                // Each byte is an escape of its own: the piece may cut a character.
                let (n, k) = (secret.len(), length(secret.len()));
                let bytes = if at_end { &secret.as_bytes()[..k] } else { &secret.as_bytes()[n - k..] };
                bytes.iter().fold(String::new(), |mut s, b| {
                    let _ = write!(s, "%{b:02X}");
                    s
                })
            }
            _ => {
                let mut padded = vec![b'x'; skip];
                padded.extend_from_slice(secret.as_bytes());
                let encoded = if form == 4 { STANDARD_NO_PAD.encode(&padded) } else { URL_SAFE_NO_PAD.encode(&padded) };
                // The characters made of the value's bits alone.
                let (first, last) = ((8 * skip).div_ceil(6), 8 * padded.len() / 6);
                let k = length(last - first);
                if at_end { encoded[..first + k].to_string() } else { encoded[last - k..last].to_string() }
            }
        };
        let text = if at_end { format!("one\nx {piece}") } else { format!("one\n{piece} y\nz") };
        let out = tail(text.as_bytes(), true, &Held::new([secret.clone()]), &lines(500));
        let line = out.log.split('\n').nth(1).expect("its line");
        if at_end {
            prop_assert!(line.ends_with(REMOVED), "{piece:?} of {secret:?} in {:?}", out.log);
        } else {
            prop_assert!(line.starts_with(REMOVED), "{piece:?} of {secret:?} in {:?}", out.log);
        }
    }
}

// ---- time ----

/// A megabyte of the window, of `unit` over and over.
fn megabyte_of(unit: &str) -> String {
    unit.repeat((WINDOW as usize) / unit.len())
}

/// The longest one filter of a megabyte may take here, in a debug build on a busy machine: a filter that reads the
/// text once per marker in it takes minutes.
const FILTER_TIME_MAX: std::time::Duration = std::time::Duration::from_secs(20);

#[test]
fn a_megabyte_of_any_marker_over_and_over_is_filtered_in_time() {
    let held = Held::default();
    for unit in [
        "ghs_",
        "eyJa",
        "x-----END",
        "-----BEGIN",
        "a://",
        "bearer ",
        "authorization: ",
        "key=\"",
        "%41",
        "%2525",
        "A1b2A1b2A1b2A1b2A1b2A1b2A1b2A1b2A1b2A1b2A1b2 ",
        "\n",
    ] {
        let text = megabyte_of(unit);
        let started = std::time::Instant::now();
        let out = filter(&text, &held);
        let took = started.elapsed();
        assert!(took < FILTER_TIME_MAX, "{unit:?}: {took:?}");
        assert!(out.len() <= 3 * text.len(), "{unit:?}");
    }
    // Ends before begins, each on a long line: every marker reads its line once at most.
    let text = format!("{}{}", "-----END".repeat(1 << 16), "-----BEGIN".repeat(1 << 16));
    let started = std::time::Instant::now();
    filter(&text, &held);
    assert!(started.elapsed() < FILTER_TIME_MAX, "{:?}", started.elapsed());
}

#[test]
fn a_megabyte_of_line_edges_is_filtered_in_time() {
    // Each byte of a blank character or an escape cut in two at a line's edge is where a piece may start or end, and
    // values held that start and end with them make every one of them a candidate; `%20` is a space once decoded.
    let held = held(&[
        "  ab é  cd  ",
        "\u{fffd}\u{fffd}xy\u{fffd}\u{fffd}",
        "    zzzz    ",
        "%%\u{a0}\u{b}\n\u{2028}\n%%",
    ]);
    for unit in [
        " ",
        "\u{fffd}",
        " \u{fffd}",
        "\u{a0}",
        " \n",
        "%20",
        "%2520",
        "%A",
        "%4\n1",
        "  zzzz  \n",
    ] {
        let text = megabyte_of(unit);
        let started = std::time::Instant::now();
        filter(&text, &held);
        let took = started.elapsed();
        assert!(took < FILTER_TIME_MAX, "{unit:?}: {took:?}");
    }
}

#[test]
fn a_megabyte_against_a_full_history_and_many_held_values_is_filtered_in_time() {
    // The history at its fullest: 256 values of 4 KiB, a megabyte; and 64 values held now, JIT configurations' size.
    // Random enough characters, the same each run.
    let value = |seed: u64, len: usize| -> String {
        let mut state = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (0..len)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                char::from(
                    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789"
                        [(state >> 33) as usize % 62],
                )
            })
            .collect()
    };
    let held = Held::new(
        (0..256)
            .map(|n| value(n, 4096))
            .chain((0..64).map(|n| value(1000 + n, 3000)))
            .chain((0..300).map(|n| value(5000 + n, 40))),
    );
    let ordinary: String = (0..12_000)
        .map(|i| {
            format!(
                "2026-12-05T10:00:{:02}Z INFO  cf_daemon::service a scale set is served scale_set=mac-b--codefusion-cc--runner--cf-2g id={i}\n",
                i % 60
            )
        })
        .collect();
    let started = std::time::Instant::now();
    let out = filter(&ordinary, &held);
    let took = started.elapsed();
    assert_eq!(held.len(), 620);
    assert_eq!(out, ordinary, "nothing of it is held");
    assert!(took < FILTER_TIME_MAX, "{took:?}");
}

// ---- copies of held values ----

#[global_allocator]
static WATCH: cf_secret::watch::Watch = cf_secret::watch::Watch;

#[test]
fn the_filter_lets_go_of_no_copy_of_a_held_value_unzeroed() {
    let secret = "Zq9xLm2wPq7Rt4Ys8Uv3Wx";
    // Made before the look: the test's own text, with the value in every form the filter reads.
    let text = format!(
        "a {secret} b {} c {} d {:?} e\nf {}\n{} g",
        URL_SAFE_NO_PAD.encode(format!("x{secret}")),
        secret.replace('x', "%78"),
        secret,
        &secret[..10],
        &secret[10..]
    );
    let values = vec![secret.to_string(), "a second held value".to_string()];
    let watch = cf_secret::watch::look_for(secret.as_bytes());
    let held = Held::new(values);
    let out = filter(&text, &held);
    let answer = tail(text.as_bytes(), true, &held, &lines(500));
    drop(held);
    let found = watch.found();
    drop(watch);
    assert_eq!(found, 0, "a copy was let go unzeroed");
    assert_eq!(pieces_in(&out, secret), Vec::<String>::new(), "{out}");
    assert_eq!(pieces_in(&answer.log, secret), Vec::<String>::new());
}

#[test]
fn the_values_read_for_the_filter_are_let_go_of_zeroed() {
    let wrapped = cf_secret::Secret::new("Wr4pp3dV4lu3Xq9z".to_string());
    let env = vec![
        (
            "GITHUB_TOKEN".into(),
            std::ffi::OsString::from("3nvV4lu3Xq9zAb7c"),
        ),
        ("PATH".into(), std::ffi::OsString::from("/usr/bin")),
    ];
    for value in ["Wr4pp3dV4lu3Xq9z", "3nvV4lu3Xq9zAb7c"] {
        let text = format!("[{value}]");
        let watch = cf_secret::watch::look_for(value.as_bytes());
        let held = Held::new(cf_daemon::log_tail::held_values().chain(secret_env(env.clone())));
        assert_eq!(filter(&text, &held), "[[removed]]");
        drop(held);
        assert_eq!(watch.found(), 0, "{value}");
    }
    drop(wrapped);
}

/// Whether a type shows itself through `$shown`, found at compile time for a concrete type.
macro_rules! shows {
    ($t:ty, $shown:path) => {{
        struct Probe<T>(std::marker::PhantomData<T>);
        #[allow(dead_code)]
        trait Yes {
            fn shows(&self) -> bool {
                true
            }
        }
        impl<T: $shown> Yes for Probe<T> {}
        #[allow(dead_code)]
        trait No {
            fn shows(&self) -> bool {
                false
            }
        }
        impl<T> No for &Probe<T> {}
        (&Probe::<$t>(std::marker::PhantomData)).shows()
    }};
}

#[test]
fn nothing_that_holds_held_values_can_be_printed_or_serialized() {
    // The probe sees what does.
    assert!(shows!(String, std::fmt::Debug));
    assert!(shows!(String, serde::Serialize));
    assert!(!shows!(Held, std::fmt::Debug));
    assert!(!shows!(Held, std::fmt::Display));
    assert!(!shows!(Held, serde::Serialize));
    assert!(!shows!(cf_secret::Wiped<String>, std::fmt::Debug));
    assert!(!shows!(cf_secret::Wiped<String>, std::fmt::Display));
    assert!(!shows!(cf_secret::Wiped<Vec<u8>>, serde::Serialize));
    // What the record hands out.
    assert!(!shows!(Vec<cf_secret::Wiped<Vec<u8>>>, std::fmt::Debug));
    assert!(!shows!(Vec<cf_secret::Wiped<Vec<u8>>>, serde::Serialize));
}

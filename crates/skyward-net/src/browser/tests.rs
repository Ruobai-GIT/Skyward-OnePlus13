use super::*;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

fn browser() -> Browser {
    Browser::new(Arc::new(Mutex::new(Vec::new()))).unwrap()
}
fn done(browser: &mut Browser) -> BrowserState {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(state) = browser.poll() {
            if !state.loading {
                return state;
            }
        }
        assert!(Instant::now() < deadline, "browser did not complete");
        std::thread::yield_now();
    }
}
fn fixture(body: impl Into<String>) -> (String, mpsc::Receiver<String>) {
    let body = body.into();
    raw_fixture(format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).into_bytes())
}
fn raw_fixture(response: Vec<u8>) -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/dir/start", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut request = Vec::new();
        let mut byte = [0];
        while !request.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        let headers = String::from_utf8(request.clone()).unwrap();
        let length = headers
            .lines()
            .find_map(|line| {
                line.split_once(':')
                    .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, n)| n.trim().parse::<usize>().ok())
            })
            .unwrap_or(0);
        let mut body_bytes = vec![0u8; length];
        stream.read_exact(&mut body_bytes).unwrap();
        request.extend(body_bytes);
        let _ = tx.send(String::from_utf8(request).unwrap());
        // Oversize/type rejection may intentionally close before reading this body.
        let _ = stream.write_all(&response);
    });
    (url, rx)
}
// Negative cases finish the fixture independently: they never dispatch a
// generation-changing command or Drop Browser before request counts are joined.
fn ownership_fixture(
    body: String,
) -> (String, std::thread::JoinHandle<[usize; 3]>, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let finish = Arc::new(AtomicBool::new(false));
    let server_finish = finish.clone();
    let server = std::thread::spawn(move || {
        let mut counts = [0usize; 3]; // document, submission, barrier
        loop {
            let (mut stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if server_finish.load(Ordering::SeqCst) {
                        return counts;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(error) => panic!("fixture accept failed: {error}"),
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
                assert!(request.len() < 65536);
            }
            let headers = String::from_utf8(request).unwrap();
            let length = headers
                .lines()
                .find_map(|line| {
                    line.split_once(':')
                        .filter(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            assert!(length <= 65536);
            let mut submitted = vec![0; length];
            stream.read_exact(&mut submitted).unwrap();
            let target = headers.split_whitespace().nth(1).unwrap();
            let index = match target.split('?').next().unwrap() {
                "/page" => 0,
                "/submit" => 1,
                "/barrier" => 2,
                other => panic!("unexpected fixture path: {other}"),
            };
            counts[index] += 1;
            let response = if index == 0 { body.as_str() } else { "Done" };
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", response.len(), response).unwrap();
            if index == 2 {
                return counts;
            }
        }
    });
    (origin, server, finish)
}
fn assert_ownership_blocks_submission(case: &str, source: &str) {
    let (origin, server, finish) = ownership_fixture(source.into());
    let mut browser = browser();
    assert!(
        browser
            .dispatch(Command::Navigate(format!("{origin}/page")))
            .loading
    );
    let loaded = done(&mut browser);
    assert_eq!(loaded.error, None);
    let forms = loaded.document.unwrap().forms;
    assert!(!forms.is_empty());
    let mut outcomes = Vec::new();
    for index in 0..forms.len() {
        let state = browser.dispatch(Command::Submit {
            form: index,
            values: Vec::new(),
        });
        let immediate = (state.loading, state.error.is_some());
        // Retain actual erroneous network behavior in the RED, rather than
        // cancelling it with any later command before it can be observed.
        if state.loading {
            done(&mut browser);
        }
        outcomes.push(immediate);
        // Keep this generation alive while the fixture accepts delayed work.
        let observation_end = Instant::now() + Duration::from_millis(100);
        while Instant::now() < observation_end {
            assert_eq!(browser.poll(), None);
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    finish.store(true, Ordering::SeqCst);
    let counts = server.join().unwrap();
    eprintln!(
        "F1 case={case} forms={} document_requests={} submission_requests={} barrier_requests={}",
        forms.len(),
        counts[0],
        counts[1],
        counts[2]
    );
    assert_eq!(
        counts,
        [1, 0, 0],
        "{case}: unsupported ownership queued a submission request"
    );
    for form in &forms {
        assert!(
            form.unsupported
                .as_deref()
                .is_some_and(|reason| reason.contains("Explicit form ownership")
                    && reason.contains("all forms")),
            "{case}: document-wide unsupported reason missing"
        );
    }
    assert!(
        outcomes.iter().all(|outcome| *outcome == (false, true)),
        "{case}: Submit must return error without loading"
    );
}
#[test]
fn explicit_external_form_ownership_never_submits_incomplete_data() {
    assert_ownership_blocks_submission(
        "minimal-external-file-after",
        "<form id=f action=/submit><input name=q value=ok></form><input form=f type=file name=attachment>",
    );
}

#[test]
fn explicit_ownership_positions_ids_and_control_types_disable_all_forms() {
    for method in ["get", "post"] {
        for (kind, control) in [
            ("text", "<input form=f name=token value=required>"),
            ("file", "<input form=f type=file name=attachment>"),
            (
                "select",
                "<select form=f name=choice><option>x</option></select>",
            ),
        ] {
            let form =
                format!("<form id=f method={method} action=/submit><input name=q value=ok></form>");
            for (position, source) in [
                ("before", format!("{control}{form}")),
                ("after", format!("{form}{control}")),
                (
                    "unknown-id",
                    format!("{form}{}", control.replace("form=f", "form=missing")),
                ),
                (
                    "cross-form",
                    format!(
                        "<form id=g method={method} action=/submit><input name=x value=y>{control}</form>{form}"
                    ),
                ),
            ] {
                assert_ownership_blocks_submission(&format!("{method}-{kind}-{position}"), &source);
            }
        }
    }
    for control in [
        "<input FORM='f' name=q>",
        "<input form=\"f\" name=q>",
        "<input form name=q>",
        "<input form='' name=q>",
        "<textarea form=f name=q>x</textarea>",
        "<button form=f>Send</button>",
        "<fieldset form=f></fieldset>",
        "<output form=f>x</output>",
        "<object form=f></object>",
    ] {
        let source = format!(
            "{control}<form id=f action=/submit><input name=q value=ok></form><form id=unrelated action=/submit><input name=x value=y></form>"
        );
        assert_ownership_blocks_submission("ownership-attribute-and-associated-tags", &source);
    }
}
#[test]
fn inert_ownership_text_does_not_disable_supported_inline_get_or_post() {
    let inert = "<!-- <input form=f type=file> --><script>const s='<input form=f type=file>';</script><style>/* <select form=f> */</style><div form=f data-note='<input form=f>'></div>&lt;input form=f&gt;";
    for method in ["get", "post"] {
        let source = format!(
            "{inert}<form id=f action=/submit method={method}><input name=q value=ok><input name=x data-form=f value=y><!-- <select form=f> --><script>'<input form=f>'</script><style>/* <input form=f> */</style></form>{inert}"
        );
        let (origin, server, _finish) = ownership_fixture(source);
        let mut browser = browser();
        browser.dispatch(Command::Navigate(format!("{origin}/page")));
        let loaded = done(&mut browser);
        let form = &loaded.document.as_ref().unwrap().forms[0];
        assert_eq!(form.unsupported, None);
        assert_eq!(form.fields.len(), 2);
        assert!(
            browser
                .dispatch(Command::Submit {
                    form: 0,
                    values: Vec::new()
                })
                .loading
        );
        assert_eq!(done(&mut browser).error, None);
        browser.dispatch(Command::Navigate(format!("{origin}/barrier")));
        assert_eq!(done(&mut browser).error, None);
        let counts = server.join().unwrap();
        eprintln!(
            "F1 inline-{method} document_requests={} submission_requests={} barrier_requests={}",
            counts[0], counts[1], counts[2]
        );
        assert_eq!(counts, [1, 1, 1]);
    }
}

fn stalled_fixture() -> (String, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/stalled", listener.local_addr().unwrap());
    let (accepted_tx, accepted) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut header = Vec::new();
        let mut byte = [0];
        while !header.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            header.push(byte[0]);
        }
        accepted_tx.send(()).unwrap();
        gate.recv_timeout(Duration::from_secs(5)).unwrap();
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 3\r\nConnection: close\r\n\r\nOld");
    });
    (url, accepted, release)
}
#[test]
fn stop_latest_navigation_and_drop_never_wait_for_stalled_io() {
    let (seed, _) = fixture("Seed");
    let mut browser = browser();
    browser.dispatch(Command::Navigate(seed));
    let committed = done(&mut browser).document;
    let (stalled, accepted, release) = stalled_fixture();
    browser.dispatch(Command::Navigate(stalled.clone()));
    accepted.recv_timeout(Duration::from_secs(2)).unwrap();
    let (latest, latest_request) = fixture("Latest");
    let start = Instant::now();
    for i in 0..2000 {
        browser.dispatch(Command::Navigate(format!("{stalled}?discard={i}")));
        assert!(browser.poll().is_none());
    }
    let stop = browser.dispatch(Command::Stop);
    assert!(!stop.loading);
    assert_eq!(stop.document, committed);
    assert!(stop.error.unwrap().contains("Stopped"));
    assert!(browser.dispatch(Command::Navigate(latest)).loading);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "dispatch/poll blocked behind network"
    );
    assert!(
        latest_request.try_recv().is_err(),
        "more than one I/O operation ran concurrently"
    );
    release.send(()).unwrap();
    assert_eq!(done(&mut browser).document.unwrap().text, "Latest");
    latest_request.recv_timeout(Duration::from_secs(1)).unwrap();
    let (stalled, accepted, release) = stalled_fixture();
    browser.dispatch(Command::Navigate(stalled));
    accepted.recv_timeout(Duration::from_secs(2)).unwrap();
    let start = Instant::now();
    drop(browser);
    assert!(
        start.elapsed() < Duration::from_millis(250),
        "Drop joined blocked I/O"
    );
    release.send(()).unwrap();
}
#[test]
fn content_encoding_binary_and_body_budgets_fail_visibly() {
    let mut cases = vec![
        ("application/octet-stream", "", b"binary".to_vec()),
        ("text/html; charset=gbk", "", b"text".to_vec()),
        (
            "text/plain",
            "Content-Encoding: gzip\r\n",
            b"bad gzip".to_vec(),
        ),
        ("text/plain", "", vec![0xff]),
        ("text/plain", "", b"a\0b".to_vec()),
        ("text/html", "", b"<meta charset=shift_jis>text".to_vec()),
    ];
    cases.push(("text/plain", "", vec![b'a'; 512 * 1024 + 1]));
    for (kind, extra, body) in cases {
        let mut response = format!("HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n", body.len()).into_bytes();
        response.extend(body);
        let (url, _) = raw_fixture(response);
        let mut browser = browser();
        browser.dispatch(Command::Navigate(url));
        let state = done(&mut browser);
        assert!(state.error.is_some());
        assert!(state.document.is_none());
    }
    // No Content-Length: the streaming +1-byte detector must still enforce the limit.
    let mut response =
        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n".to_vec();
    response.extend(vec![b'a'; 512 * 1024 + 1]);
    let (url, _) = raw_fixture(response);
    let mut browser = browser();
    browser.dispatch(Command::Navigate(url));
    assert!(done(&mut browser).error.unwrap().contains("512 KiB"));
}
#[test]
fn extraction_and_history_limits_are_visible_and_utf8_valid() {
    let source = format!(
        "<title>{}</title>{}{}{}",
        "标".repeat(300),
        "中".repeat(24000),
        "<a href='/next'>Link</a>".repeat(140),
        "<form><input name=q></form>".repeat(10)
    );
    let (url, _) = fixture(source);
    let mut browser = browser();
    browser.dispatch(Command::Navigate(url));
    let doc = done(&mut browser).document.unwrap();
    assert_eq!(doc.title.chars().count(), 256);
    assert!(doc.text.len() <= 64 * 1024);
    assert!(doc.text.contains("display truncated"));
    assert_eq!(doc.links.len(), 128);
    assert_eq!(doc.forms.len(), 8);
    assert!(doc.truncated);
    for i in 0..11 {
        let (url, _) = fixture(format!("Page {i}"));
        browser.dispatch(Command::Navigate(url));
        done(&mut browser);
    }
    let mut count = 0;
    while browser.dispatch(Command::Back).can_back {
        count += 1;
        assert!(count < 8);
    }
    assert_eq!(count, 6);
    let (url, _) = fixture("Branch");
    browser.dispatch(Command::Navigate(url));
    assert!(!done(&mut browser).can_forward);
}
#[test]
fn rejects_non_http_credentials_and_oversized_urls_without_io() {
    let mut browser = browser();
    for address in [
        "javascript:alert(1)".into(),
        "file:///etc/passwd".into(),
        "ftp://127.0.0.1/x".into(),
        "http://user:pass@127.0.0.1/x".into(),
        "http:///".into(),
        format!("http://127.0.0.1/{}", "a".repeat(4096)),
    ] {
        let state = browser.dispatch(Command::Navigate(address));
        assert!(!state.loading);
        assert!(state.error.is_some());
        assert!(browser.poll().is_none());
    }
}
#[test]
fn redirects_enforce_hops_schemes_and_post_replay_policy() {
    for status in [301, 302, 307, 308] {
        let (target, captured) = raw_fixture(format!("HTTP/1.1 {status} Redirect\r\nLocation: http://127.0.0.1:9/no-replay\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes());
        let (page, _) = fixture(format!(
            "<form method=post action='{target}'><input name=q></form>"
        ));
        let mut browser = browser();
        browser.dispatch(Command::Navigate(page));
        done(&mut browser);
        browser.dispatch(Command::Submit {
            form: 0,
            values: vec![],
        });
        assert!(
            done(&mut browser)
                .error
                .unwrap()
                .contains("POST redirect requires resubmit")
        );
        assert!(
            captured
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .starts_with("POST ")
        );
    }
    let (target, captured_get) = fixture("After 303");
    let (redirect, captured_post) = raw_fixture(format!("HTTP/1.1 303 See Other\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes());
    let (page, _) = fixture(format!(
        "<form method=post action='{redirect}'><input name=q></form>"
    ));
    let mut browser = browser();
    browser.dispatch(Command::Navigate(page));
    done(&mut browser);
    browser.dispatch(Command::Submit {
        form: 0,
        values: vec![],
    });
    assert_eq!(done(&mut browser).document.unwrap().text, "After 303");
    assert!(
        captured_post
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .starts_with("POST ")
    );
    assert!(
        captured_get
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .starts_with("GET ")
    );
    assert!(
        browser
            .dispatch(Command::Reload)
            .error
            .unwrap()
            .contains("resubmit form explicitly")
    );
    let mut next = "http://127.0.0.1:9/beyond-limit".to_string();
    for _ in 0..6 {
        next = raw_fixture(format!("HTTP/1.1 302 Found\r\nLocation: {next}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()).0;
    }
    browser.dispatch(Command::Navigate(next));
    assert!(done(&mut browser).error.unwrap().contains("Redirect limit"));
    let (target, _) = raw_fixture(b"HTTP/1.1 302 Found\r\nLocation: javascript:alert(1)\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec());
    browser.dispatch(Command::Navigate(target));
    assert!(done(&mut browser).error.unwrap().contains("Only http(s)"));
}
#[test]
fn field_and_total_encoded_submission_budgets_reject_incomplete_forms() {
    for input in [
        "<input name=q>".repeat(33),
        format!("<input name='{}'>", "n".repeat(4097)),
        format!("<input name=q value='{}'>", "v".repeat(4097)),
    ] {
        let (url, _) = fixture(format!("<form>{input}</form>"));
        let mut browser = browser();
        browser.dispatch(Command::Navigate(url));
        let doc = done(&mut browser).document.unwrap();
        assert!(doc.truncated);
        assert!(doc.forms[0].unsupported.is_some());
        assert!(doc.forms[0].fields.len() <= 32);
        assert!(
            browser
                .dispatch(Command::Submit {
                    form: 0,
                    values: vec![]
                })
                .error
                .is_some()
        );
    }
    let fields = (0..6)
        .map(|i| format!("<input name=q{i}>"))
        .collect::<String>();
    let (url, _) = fixture(format!("<form method=post>{fields}</form>"));
    let mut browser = browser();
    browser.dispatch(Command::Navigate(url));
    done(&mut browser);
    let state = browser.dispatch(Command::Submit {
        form: 0,
        values: (0..6).map(|i| (i, "中".repeat(1365))).collect(),
    });
    assert!(!state.loading);
    assert!(state.error.unwrap().contains("64 KiB"));
}
#[test]
fn entities_comments_and_malformed_html_do_not_expose_script_or_head_content() {
    let (url, _) = fixture(
        "<head><title>A &amp; &#x4e2d;</title>HIDDEN<style>HIDDEN</style></head><!-- HIDDEN --><script>HIDDEN</scripture>HIDDEN</script><p title='a > b'>Visible &lt;&gt; &#20013;</p><a href='javascript:alert(1)'>Unsafe</a><form><input name=q",
    );
    let mut browser = browser();
    browser.dispatch(Command::Navigate(url));
    let doc = done(&mut browser).document.unwrap();
    assert_eq!(doc.title, "A & 中");
    assert!(!doc.text.contains("HIDDEN"));
    assert!(doc.text.contains("Visible <> 中"));
    assert!(doc.links.is_empty());
    assert!(doc.forms[0].unsupported.is_some());
}
#[test]
fn plain_text_preserves_lines_and_visibly_labels_truncation() {
    let body = format!("Line one\nLine two\n{}", "中".repeat(24000));
    let (url, _) = raw_fixture(format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).into_bytes());
    let mut browser = browser();
    browser.dispatch(Command::Navigate(url));
    let doc = done(&mut browser).document.unwrap();
    assert!(doc.text.starts_with("Line one\nLine two\n"));
    assert!(doc.truncated);
    assert!(doc.text.len() <= 64 * 1024);
    assert!(doc.text.contains("display truncated"));
}
#[test]
fn huge_post_result_retains_resubmission_guard_when_history_budget_evicts() {
    let input = format!("<input name='{}'>", "n".repeat(4096));
    let response = format!(
        "{}<form>{}</form>",
        format!("<form>{}</form>", input.repeat(32)).repeat(3),
        input.repeat(31)
    );
    assert!(response.len() <= 512 * 1024);
    let (mut target, submitted) = fixture(response);
    target.push_str(&"a".repeat(4096 - target.len()));
    let (page, _) = fixture(format!(
        "<form method=post action='{target}'><input name=q></form>"
    ));
    let mut browser = browser();
    browser.dispatch(Command::Navigate(page));
    done(&mut browser);
    browser.dispatch(Command::Submit {
        form: 0,
        values: vec![],
    });
    let loaded = done(&mut browser);
    assert_eq!(loaded.error, None);
    assert!(loaded.document.is_some());
    let request = submitted.recv_timeout(Duration::from_secs(1)).unwrap();
    assert!(request.starts_with("POST "));
    let reload = browser.dispatch(Command::Reload);
    assert!(
        !reload.loading,
        "POST source method was lost on history eviction"
    );
    assert!(reload.error.unwrap().contains("resubmit form explicitly"));
}
#[test]
fn transport_explicitly_requests_identity_encoding() {
    let (url, captured) = fixture("Readable");
    let mut browser = browser();
    browser.dispatch(Command::Navigate(url));
    done(&mut browser);
    let request = captured
        .recv_timeout(Duration::from_secs(1))
        .unwrap()
        .to_ascii_lowercase();
    assert!(
        request
            .lines()
            .any(|line| line == "accept-encoding: identity")
    );
}
#[test]
fn rejects_unsupported_forms_and_hidden_or_oversized_overrides() {
    for control in [
        "<input type=file name=f>",
        "<select name=x></select>",
        "<input type=checkbox name=x>",
        "<textarea name=x></textarea>",
        "<input type=radio name=x>",
    ] {
        let (page, _) = fixture(format!("<form>{control}<input name=q value=ok></form>"));
        let mut browser = browser();
        browser.dispatch(Command::Navigate(page));
        assert!(
            done(&mut browser).document.unwrap().forms[0]
                .unsupported
                .is_some()
        );
        let submitted = browser.dispatch(Command::Submit {
            form: 0,
            values: vec![],
        });
        assert!(!submitted.loading);
        assert!(submitted.error.is_some());
    }
    let (page, _) = fixture(
        "<form enctype=multipart/form-data><input name=q></form><form action='javascript:alert(1)'><input name=q></form><form><input type=hidden name=t value=TOKEN><input name=q></form>",
    );
    let mut browser = browser();
    browser.dispatch(Command::Navigate(page));
    let loaded = done(&mut browser);
    assert!(
        loaded.document.as_ref().unwrap().forms[..2]
            .iter()
            .all(|f| f.unsupported.is_some())
    );
    for values in [
        vec![(0, "tamper".into())],
        vec![(2, "invalid".into())],
        vec![(1, "a".into()), (1, "b".into())],
        vec![(1, "a".repeat(4097))],
    ] {
        let state = browser.dispatch(Command::Submit { form: 2, values });
        assert!(!state.loading);
        assert!(state.error.is_some());
    }
}
#[test]
fn many_script_style_blocks_have_bounded_parse_latency_and_stay_hidden() {
    let source = format!(
        "{}Visible",
        "<ScRiPt>secret</sCrIpT><STYLE>hidden</style>".repeat(11000)
    );
    assert!(source.len() < 512 * 1024);
    let (url, _) = fixture(source);
    let mut browser = browser();
    let start = Instant::now();
    browser.dispatch(Command::Navigate(url));
    let state = done(&mut browser);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "bounded 512KiB parsing took too long"
    );
    assert_eq!(state.document.unwrap().text, "Visible");
}
#[test]
fn debug_summaries_hide_urls_queries_passwords_tokens_and_response_content() {
    const SECRET: &str = "SENTINEL_DO_NOT_LOG";
    let field = FormField {
        name: SECRET.into(),
        label: SECRET.into(),
        value: SECRET.into(),
        kind: FieldKind::Password,
    };
    let form = Form {
        action: format!("http://127.0.0.1/{SECRET}?token={SECRET}"),
        method: Method::Post,
        fields: vec![field.clone()],
        submit_label: SECRET.into(),
        unsupported: Some(SECRET.into()),
    };
    let link = Link {
        label: SECRET.into(),
        url: form.action.clone(),
    };
    let doc = Document {
        url: form.action.clone(),
        title: SECRET.into(),
        text: SECRET.into(),
        status: 200,
        links: vec![link.clone()],
        forms: vec![form.clone()],
        truncated: false,
    };
    let state = BrowserState {
        address: form.action.clone(),
        document: Some(doc.clone()),
        error: Some(SECRET.into()),
        ..BrowserState::default()
    };
    let outputs = [
        format!("{:?}", Command::Navigate(form.action.clone())),
        format!(
            "{:?}",
            Command::Submit {
                form: 0,
                values: vec![(0, SECRET.into())]
            }
        ),
        format!("{field:?}"),
        format!("{form:?}"),
        format!("{link:?}"),
        format!("{doc:?}"),
        format!("{state:?}"),
    ];
    for output in outputs {
        assert!(!output.contains(SECRET), "sensitive content in Debug");
        assert!(!output.contains("http://"));
    }
}
#[test]
fn redirected_error_document_uses_final_url_as_link_and_form_base() {
    let body = "<a href='../help'>Help</a><form><input name=q></form>Not found here!";
    let (final_url, _) = raw_fixture(format!("HTTP/1.1 404 Not Found\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).into_bytes());
    let (start, _) = raw_fixture(format!("HTTP/1.1 302 Found\r\nLocation: {final_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes());
    let mut browser = browser();
    browser.dispatch(Command::Navigate(start));
    let state = done(&mut browser);
    assert_eq!(state.error, None);
    let doc = state.document.unwrap();
    assert_eq!(doc.status, 404);
    assert_eq!(doc.url, final_url);
    assert_eq!(doc.forms[0].action, final_url);
    assert_eq!(doc.links[0].url, final_url.replace("/dir/start", "/help"));
    assert!(doc.text.contains("Not found"));
}
#[test]
fn forms_encode_get_and_post_and_never_reload_post() {
    for method in ["get", "post"] {
        let (target, submitted) = fixture("Submitted");
        let (page, _) = fixture(format!(
            "<form method='{method}' action='{target}?old=1'><input type=hidden name=x value='a&amp;b'><input name=x value='old'><input type=password name=p value=DO_NOT_RETAIN><input type=submit value=Send></form>"
        ));
        let mut browser = browser();
        browser.dispatch(Command::Navigate(page));
        let loaded = done(&mut browser);
        let forms = &loaded.document.as_ref().unwrap().forms;
        assert_eq!(forms.len(), 1);
        assert_eq!(forms[0].fields[2].value, "");
        assert!(
            browser
                .dispatch(Command::Submit {
                    form: 0,
                    values: vec![(1, "中文 &".into()), (2, "secret".into())]
                })
                .loading
        );
        assert_eq!(done(&mut browser).document.unwrap().text, "Submitted");
        let request = submitted.recv_timeout(Duration::from_secs(1)).unwrap();
        let expected = "x=a%26b&x=%E4%B8%AD%E6%96%87+%26&p=secret";
        if method == "get" {
            assert!(request.starts_with(&format!("GET /dir/start?{expected} HTTP/1.1\r\n")));
        } else {
            assert!(request.starts_with("POST /dir/start?old=1 HTTP/1.1\r\n"));
            assert!(request.ends_with(expected));
            let reload = browser.dispatch(Command::Reload);
            assert!(!reload.loading);
            assert!(reload.error.unwrap().contains("resubmit form explicitly"));
        }
        let cached = browser.dispatch(Command::Back);
        assert!(!cached.loading);
        assert_eq!(cached.document.unwrap().forms[0].fields[2].value, "");
        assert!(!browser.dispatch(Command::Forward).loading);
    }
}
#[test]
fn follow_and_history_restore_cached_documents_without_network() {
    let (next, next_request) = fixture("Second");
    let (first, first_request) = fixture(format!("<a href='{next}'>Next</a>"));
    let mut browser = browser();
    browser.dispatch(Command::Navigate(first.clone()));
    let first_doc = done(&mut browser).document.unwrap();
    assert!(browser.dispatch(Command::Follow(0)).loading);
    let loaded = done(&mut browser);
    assert_eq!(loaded.document.as_ref().unwrap().text, "Second");
    assert!(loaded.can_back);
    let back = browser.dispatch(Command::Back);
    assert!(!back.loading);
    assert_eq!(back.document, Some(first_doc));
    assert!(back.can_forward);
    let forward = browser.dispatch(Command::Forward);
    assert!(!forward.loading);
    assert_eq!(forward.document.unwrap().text, "Second");
    // Both listeners close after the first request, so cached navigation succeeds offline.
    assert!(first_request.recv_timeout(Duration::from_secs(1)).is_ok());
    assert!(next_request.recv_timeout(Duration::from_secs(1)).is_ok());
    assert_eq!(browser.poll(), None);
}
#[test]
fn navigate_reads_html_and_resolves_relative_link() {
    let (url, request) = fixture(
        "<html><head><title>A &amp; B</title><style>HIDE</style></head><body>Hello <b>world</b><script>SECRET</script><a href='../next?x=1&amp;y=2'>Next</a></body></html>",
    );
    let mut browser = browser();
    let state = browser.dispatch(Command::Navigate(url.clone()));
    assert!(state.loading);
    let state = done(&mut browser);
    assert_eq!(state.error, None);
    let doc = state.document.unwrap();
    assert_eq!(doc.title, "A & B");
    assert!(doc.text.contains("Hello world"));
    assert!(!doc.text.contains("SECRET"));
    assert!(!doc.text.contains("HIDE"));
    assert_eq!(
        doc.links,
        vec![Link {
            label: "Next".into(),
            url: url.replace("/dir/start", "/next?x=1&y=2")
        }]
    );
    assert!(
        request
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .starts_with("GET /dir/start HTTP/1.1")
    );
}

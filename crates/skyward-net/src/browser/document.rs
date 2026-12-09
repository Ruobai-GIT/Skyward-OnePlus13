use super::*;

pub(super) fn parse(base: &Url, source: &str, status: u16, html: bool) -> Result<Document, String> {
    let mut doc = Document {
        url: base.to_string(),
        title: String::new(),
        text: String::new(),
        status,
        links: Vec::new(),
        forms: Vec::new(),
        truncated: false,
    };
    if !html {
        append(&mut doc.text, source, TEXT_LIMIT, &mut doc.truncated);
        if doc.truncated {
            mark_truncated(&mut doc);
        }
        return Ok(doc);
    }
    let mut rest = source;
    let mut skip: Option<String> = None;
    let mut in_head = false;
    let mut in_title = false;
    let mut anchor: Option<(String, String)> = None;
    let mut form: Option<Form> = None;
    let mut explicit_form_ownership = false;
    while !rest.is_empty() {
        if let Some(tag) = skip.as_ref() {
            // Scan only the bytes being consumed: lowercasing the whole remaining
            // document for every tiny script/style block made this quadratic.
            let close = format!("</{tag}");
            let bytes = rest.as_bytes();
            let Some(index) =
                bytes
                    .windows(close.len())
                    .enumerate()
                    .find_map(|(index, candidate)| {
                        let boundary = bytes
                            .get(index + close.len())
                            .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/'));
                        (boundary && candidate.eq_ignore_ascii_case(close.as_bytes()))
                            .then_some(index)
                    })
            else {
                break;
            };
            rest = &rest[index..];
            skip = None;
        }
        let (text, tail) = rest.split_once('<').unwrap_or((rest, ""));
        if in_title {
            let decoded = entities(text);
            let remaining = 256usize.saturating_sub(doc.title.chars().count());
            if decoded.chars().count() > remaining {
                doc.truncated = true;
            }
            doc.title.extend(decoded.chars().take(remaining));
        } else if !in_head {
            let decoded = entities(text);
            normalized(&mut doc.text, &decoded, TEXT_LIMIT, &mut doc.truncated);
            if let Some((_, label)) = anchor.as_mut() {
                normalized(label, &decoded, FIELD_LIMIT, &mut doc.truncated);
            }
        }
        if tail.is_empty() {
            break;
        }
        if tail.starts_with("!--") {
            let Some(end) = tail.find("-->") else {
                break;
            };
            rest = &tail[end + 3..];
            continue;
        }
        let Some(end) = tag_end(tail) else {
            break;
        };
        let token = &tail[..end];
        rest = &tail[end + 1..];
        let closing = token.trim_start().starts_with('/');
        let inner = token.trim().trim_start_matches('/').trim_start();
        let name_end = inner
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(inner.len());
        let name = inner[..name_end].to_ascii_lowercase();
        let attrs = &inner[name_end..];
        // Explicit ownership can refer forwards/backwards or override nesting.
        // This subset does not resolve IDs: conservatively disable all forms.
        // Inspect real start-tag tokens only, after comment/raw-text skipping.
        if !closing
            && matches!(
                name.as_str(),
                "input" | "select" | "textarea" | "button" | "fieldset" | "output" | "object"
            )
            && attr(attrs, "form").is_some()
        {
            explicit_form_ownership = true;
        }
        match name.as_str() {
            "script" | "style" if !closing => {
                skip = Some(name);
                continue;
            }
            "form" if !in_head => {
                if closing {
                    if let Some(done) = form.take() {
                        push_form(&mut doc, done);
                    }
                } else {
                    if let Some(mut malformed) = form.take() {
                        malformed.unsupported = Some("Nested/malformed form".into());
                        push_form(&mut doc, malformed);
                    }
                    let method = attr(attrs, "method")
                        .unwrap_or_else(|| "get".into())
                        .to_ascii_lowercase();
                    let action = resolve(base, &attr(attrs, "action").unwrap_or_default());
                    let unsupported = if !matches!(method.as_str(), "get" | "post") {
                        Some("Unsupported form method".into())
                    } else if attr(attrs, "enctype").is_some_and(|v| {
                        !v.eq_ignore_ascii_case("application/x-www-form-urlencoded")
                    }) {
                        Some("Only URL encoded forms are supported".into())
                    } else if action.is_err() {
                        Some("Unsupported form action".into())
                    } else {
                        None
                    };
                    form = Some(Form {
                        action: action.map(|u| u.to_string()).unwrap_or_default(),
                        method: if method == "post" {
                            Method::Post
                        } else {
                            Method::Get
                        },
                        fields: Vec::new(),
                        submit_label: "Submit".into(),
                        unsupported,
                    });
                }
            }
            "input" if !closing && !in_head => {
                if let Some(form) = form.as_mut() {
                    input(form, attrs, &mut doc.truncated);
                }
            }
            "select" | "textarea" | "button" | "fieldset" if !closing && !in_head => {
                if let Some(form) = form.as_mut() {
                    form.unsupported = Some("This form uses unsupported controls".into());
                }
            }
            "meta" if !closing => {
                if let Some(charset) = attr(attrs, "charset") {
                    content_kind(&format!("text/html; charset={charset}"))?;
                }
                if attr(attrs, "http-equiv").is_some_and(|v| v.eq_ignore_ascii_case("content-type"))
                {
                    if let Some(content) = attr(attrs, "content") {
                        content_kind(&content)?;
                    }
                }
            }
            "head" => in_head = !closing,
            "title" => in_title = !closing,
            "a" if !in_head => {
                if let Some((url, label)) = anchor.take() {
                    push_link(&mut doc, url, label);
                }
                if !closing {
                    if let Some(href) = attr(attrs, "href") {
                        if let Ok(url) = resolve(base, &href) {
                            anchor = Some((url.to_string(), String::new()));
                        }
                    }
                }
            }
            "br" | "p" | "div" | "li" | "h1" | "h2" | "h3" | "h4" | "tr" | "pre" | "hr"
                if !in_head =>
            {
                if !doc.text.ends_with('\n') {
                    append(&mut doc.text, "\n", TEXT_LIMIT, &mut doc.truncated);
                }
            }
            _ => {}
        }
    }
    if let Some((url, label)) = anchor {
        push_link(&mut doc, url, label);
    }
    if let Some(mut form) = form {
        form.unsupported = Some("Unclosed form".into());
        push_form(&mut doc, form);
    }
    if explicit_form_ownership {
        for form in &mut doc.forms {
            form.unsupported = Some(
                "Explicit form ownership is unsupported; all forms on this page are disabled"
                    .into(),
            );
        }
    }
    doc.title = doc.title.split_whitespace().collect::<Vec<_>>().join(" ");
    doc.text = doc.text.trim().to_owned();
    if doc.truncated {
        mark_truncated(&mut doc);
    }
    Ok(doc)
}
fn input(form: &mut Form, attrs: &str, truncated: &mut bool) {
    if attr(attrs, "disabled").is_some() {
        return;
    }
    let kind = attr(attrs, "type")
        .unwrap_or_else(|| "text".into())
        .to_ascii_lowercase();
    if attr(attrs, "formaction").is_some()
        || attr(attrs, "formmethod").is_some()
        || attr(attrs, "formenctype").is_some()
        || attr(attrs, "form").is_some()
    {
        form.unsupported = Some("Form overrides are unsupported".into());
        return;
    }
    if kind == "reset" || kind == "button" {
        return;
    }
    if kind == "submit" {
        let value = attr(attrs, "value").unwrap_or_else(|| "Submit".into());
        form.submit_label = value.chars().take(128).collect();
        // Multiple named submitters need a submitter selector absent from the basic Interface.
        if attr(attrs, "name").is_some() {
            form.unsupported = Some("Named submit buttons are unsupported".into());
        }
        return;
    }
    let kind = match kind.as_str() {
        "text" | "search" | "email" | "url" | "tel" | "number" => FieldKind::Text,
        "password" => FieldKind::Password,
        "hidden" => FieldKind::Hidden,
        _ => {
            form.unsupported = Some("This form uses unsupported input controls".into());
            return;
        }
    };
    let Some(name) = attr(attrs, "name").filter(|v| !v.is_empty()) else {
        return;
    };
    let value = if kind == FieldKind::Password {
        String::new()
    } else {
        attr(attrs, "value").unwrap_or_default()
    };
    if form.fields.len() >= 32 || name.len() > FIELD_LIMIT || value.len() > FIELD_LIMIT {
        *truncated = true;
        form.unsupported = Some("Form field budget exceeded".into());
        return;
    }
    let label = attr(attrs, "aria-label")
        .or_else(|| attr(attrs, "placeholder"))
        .filter(|v| v.len() <= FIELD_LIMIT)
        .unwrap_or_else(|| name.clone());
    form.fields.push(FormField {
        name,
        label,
        value,
        kind,
    });
}
fn push_form(doc: &mut Document, form: Form) {
    if doc.forms.len() < 8 {
        doc.forms.push(form);
    } else {
        doc.truncated = true;
    }
}
fn push_link(doc: &mut Document, url: String, label: String) {
    if doc.links.len() < 128 {
        doc.links.push(Link {
            label: if label.trim().is_empty() {
                "Link".into()
            } else {
                label.trim().into()
            },
            url,
        });
    } else {
        doc.truncated = true;
    }
}
fn tag_end(s: &str) -> Option<usize> {
    let mut quote = None;
    for (i, b) in s.bytes().enumerate() {
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'\'' || b == b'"' {
            quote = Some(b);
        } else if b == b'>' {
            return Some(i);
        }
    }
    None
}
fn attr(s: &str, wanted: &str) -> Option<String> {
    let mut rest = s;
    while !rest.is_empty() {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '/');
        let end = rest
            .find(|c: char| c.is_ascii_whitespace() || c == '=' || c == '/')
            .unwrap_or(rest.len());
        if end == 0 {
            break;
        }
        let name = &rest[..end];
        rest = rest[end..].trim_start();
        let mut value = "";
        if let Some(next) = rest.strip_prefix('=') {
            rest = next.trim_start();
            if rest.starts_with(['\'', '"']) {
                let quote = rest.as_bytes()[0] as char;
                rest = &rest[1..];
                let end = rest.find(quote).unwrap_or(rest.len());
                value = &rest[..end];
                rest = rest.get(end + 1..).unwrap_or("");
            } else {
                let end = rest
                    .find(|c: char| c.is_ascii_whitespace())
                    .unwrap_or(rest.len());
                value = &rest[..end];
                rest = &rest[end..];
            }
        }
        if name.eq_ignore_ascii_case(wanted) {
            return Some(entities_with_limit(value, FIELD_LIMIT + 1));
        }
    }
    None
}
fn entities(s: &str) -> String {
    entities_with_limit(s, s.len())
}
fn entities_with_limit(s: &str, limit: usize) -> String {
    let mut out = String::with_capacity(s.len().min(limit));
    let mut rest = s;
    while let Some(index) = rest.find('&') {
        if decode_append(&mut out, &rest[..index], limit) {
            return out;
        }
        rest = &rest[index + 1..];
        let end = rest.as_bytes().iter().take(16).position(|b| *b == b';');
        let decoded = end.and_then(|end| {
            let name = &rest[..end];
            match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" | "#39" => Some('\''),
                "nbsp" => Some(' '),
                _ => name
                    .strip_prefix("#x")
                    .or_else(|| name.strip_prefix("#X"))
                    .and_then(|v| u32::from_str_radix(v, 16).ok())
                    .or_else(|| name.strip_prefix('#').and_then(|v| v.parse().ok()))
                    .and_then(char::from_u32),
            }
        });
        if let (Some(end), Some(ch)) = (end, decoded) {
            let mut bytes = [0u8; 4];
            if decode_append(&mut out, ch.encode_utf8(&mut bytes), limit) {
                return out;
            }
            rest = &rest[end + 1..];
        } else if decode_append(&mut out, "&", limit) {
            return out;
        }
    }
    decode_append(&mut out, rest, limit);
    out
}
fn decode_append(out: &mut String, text: &str, limit: usize) -> bool {
    let mut clipped = false;
    append(out, text, limit, &mut clipped);
    // Attribute decoding uses limit=FIELD_LIMIT+1. Keep an over-limit sentinel
    // even when the final UTF-8 scalar crosses the boundary. Callers reject it.
    if clipped {
        while out.len() < limit {
            out.push('!');
        }
    }
    clipped
}
fn normalized(out: &mut String, s: &str, limit: usize, truncated: &mut bool) {
    for c in s.chars() {
        let c = if c.is_whitespace() { ' ' } else { c };
        if c == ' ' && (out.is_empty() || out.ends_with([' ', '\n'])) {
            continue;
        }
        if out.len() + c.len_utf8() > limit {
            *truncated = true;
            break;
        }
        if !c.is_control() {
            out.push(c);
        }
    }
}
fn append(out: &mut String, s: &str, limit: usize, truncated: &mut bool) {
    let available = limit.saturating_sub(out.len());
    let mut end = s.len().min(available);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    out.push_str(&s[..end]);
    *truncated |= end < s.len();
}
fn mark_truncated(doc: &mut Document) {
    const NOTE: &str = "\n[Document display truncated]";
    let mut end = doc.text.len().min(TEXT_LIMIT - NOTE.len());
    while !doc.text.is_char_boundary(end) {
        end -= 1;
    }
    doc.text.truncate(end);
    doc.text.push_str(NOTE);
}

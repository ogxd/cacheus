//! Variables a log line or a response header can use, written `$name` or `${name}`.
//! Request and response variables are resolved lazily when rendering, avoiding per-request allocations.

use std::borrow::Cow;

use hyper::{header::HOST, Request, Response};

use crate::{buffered_body::BufferedBody, cache_status, CallContext};

pub const METHOD: &str = "$method";
/// Path and query as received.
pub const PATH: &str = "$path";
/// Path and query, percent-decoded: `models%2Fb` reads `models/b`.
pub const PATH_DECODED: &str = "$path_decoded";
pub const HOST_NAME: &str = "$host";
/// HTTP code of the response, or `none` when there is no response.
pub const STATUS: &str = "$status";
pub const BODY_BYTES: &str = "$body_bytes";
/// Response body length in binary units: `812 B`, `3.4 KiB`, `117.0 MiB`.
pub const BODY_SIZE: &str = "$body_size";
/// Milliseconds since the request arrived.
pub const DURATION_MS: &str = "$duration_ms";
pub const FORWARD_TARGET: &str = "$forward_target";

/// Rendered in place of a variable that has no value.
pub const UNSET: &str = "-";

#[cfg(test)]
pub fn set_request_variables(context: &mut CallContext, request: &Request<BufferedBody>) {
    let path = request.uri().path_and_query().map_or_else(|| request.uri().path().to_string(), |p| p.as_str().to_string());
    let host = request.headers().get(HOST).and_then(|h| h.to_str().ok()).map(str::to_string).or_else(|| request.uri().authority().map(|a| a.to_string()));
    context.set_extra_var(METHOD, request.method().to_string());
    context.set_extra_var(PATH_DECODED, percent_decode(&path));
    context.set_extra_var(PATH, path);
    if let Some(host) = host {
        context.set_extra_var(HOST_NAME, host);
    }
}

fn value<'a>(
    name: &str,
    context: &'a CallContext,
    request: Option<&'a Request<BufferedBody>>,
    response: &Option<Response<BufferedBody>>,
) -> Option<Cow<'a, str>> {
    let body_len = || response.as_ref().map(|r| r.body().body_bytes().len());
    match name {
        METHOD => request
            .map(|r| Cow::Borrowed(r.method().as_str()))
            .or_else(|| context.extra_var(METHOD).map(Cow::Borrowed)),
        PATH => request
            .map(|r| Cow::Borrowed(r.uri().path_and_query().map_or_else(|| r.uri().path(), |p| p.as_str())))
            .or_else(|| context.extra_var(PATH).map(Cow::Borrowed)),
        PATH_DECODED => request
            .map(|r| {
                let raw = r.uri().path_and_query().map_or_else(|| r.uri().path(), |p| p.as_str());
                Cow::Owned(percent_decode(raw))
            })
            .or_else(|| context.extra_var(PATH_DECODED).map(Cow::Borrowed)),
        HOST_NAME => request
            .and_then(|r| {
                r.headers()
                    .get(HOST)
                    .and_then(|h| h.to_str().ok())
                    .map(Cow::Borrowed)
                    .or_else(|| r.uri().authority().map(|a| Cow::Borrowed(a.as_str())))
            })
            .or_else(|| context.extra_var(HOST_NAME).map(Cow::Borrowed)),
        STATUS => Some(response.as_ref().map_or(Cow::Borrowed("none"), |r| Cow::Owned(r.status().as_u16().to_string()))),
        BODY_BYTES => body_len().map(|len| Cow::Owned(len.to_string())),
        BODY_SIZE => body_len().map(|len| Cow::Owned(human_size(len))),
        DURATION_MS => Some(Cow::Owned(context.received_at.elapsed().as_millis().to_string())),
        cache_status::VARIABLE => Some(Cow::Borrowed(context.cache_status())),
        cache_status::OUTCOME_VARIABLE => Some(Cow::Borrowed(
            context
                .cache_outcome
                .unwrap_or_else(|| cache_status::outcome(context.cache_status())),
        )),
        FORWARD_TARGET => context
            .forward_target
            .as_deref()
            .map(Cow::Borrowed)
            .or_else(|| context.extra_var(FORWARD_TARGET).map(Cow::Borrowed)),
        _ => context.extra_var(name).map(Cow::Borrowed),
    }
}

/// Replaces `$name` (the longest name made of letters, digits and `_`) and `${name}` with their value, or `-` when unset.
pub fn render(
    template: &str,
    context: &CallContext,
    request: Option<&Request<BufferedBody>>,
    response: &Option<Response<BufferedBody>>,
) -> String {
    let mut rendered = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(dollar) = rest.find('$') {
        rendered.push_str(&rest[..dollar]);
        let after = &rest[dollar + 1..];
        let (name, consumed) = match after.strip_prefix('{') {
            Some(braced) => braced.find('}').map_or(("", 0), |end| (&braced[..end], end + 2)),
            None => {
                let end = after.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(after.len());
                (&after[..end], end)
            }
        };
        if name.is_empty() {
            rendered.push('$');
        } else {
            let mut key = String::with_capacity(name.len() + 1);
            key.push('$');
            key.push_str(name);
            match value(&key, context, request, response) {
                Some(v) => rendered.push_str(&v),
                None => rendered.push_str(UNSET),
            }
        }
        rest = &after[consumed..];
    }
    rendered.push_str(rest);
    rendered
}

/// Returns `Some(rendered)` if `template` can be statically resolved for a cache hit
/// (i.e. contains only literal text and `$cache_status` / `$cache_outcome`).
pub fn render_static_hit(template: &str) -> Option<String> {
    let mut rendered = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(dollar) = rest.find('$') {
        rendered.push_str(&rest[..dollar]);
        let after = &rest[dollar + 1..];
        let (name, consumed) = match after.strip_prefix('{') {
            Some(braced) => braced.find('}').map_or(("", 0), |end| (&braced[..end], end + 2)),
            None => {
                let end = after.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(after.len());
                (&after[..end], end)
            }
        };
        match name {
            "" => rendered.push('$'),
            "cache_status" => rendered.push_str(cache_status::HIT),
            "cache_outcome" => rendered.push_str(cache_status::outcome(cache_status::HIT)),
            _ => return None,
        }
        rest = &after[consumed..];
    }
    rendered.push_str(rest);
    Some(rendered)
}

fn human_size(bytes: usize) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut size = bytes as f64 / 1024.0;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    format!("{size:.1} {}", UNITS[unit])
}

fn percent_decode(text: &str) -> String {
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                decoded.push(high << 4 | low);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(variables: &[(&str, &str)]) -> CallContext {
        let mut context = CallContext::default();
        for (name, value) in variables {
            context.set_extra_var(name, value.to_string());
        }
        context
    }

    #[test]
    fn longest_name_wins() {
        let context = context(&[(PATH, "/a%2Fb"), (PATH_DECODED, "/a/b")]);

        assert_eq!(render("$path $path_decoded ${path}_decoded", &context, None, &None), "/a%2Fb /a/b /a%2Fb_decoded");
    }

    #[test]
    fn unknown_and_unset_variables_render_a_dash() {
        let context = context(&[]);

        assert_eq!(render("$nope ${nope} $forward_target $body_bytes", &context, None, &None), "- - - -");
    }

    #[test]
    fn lone_dollar_stays_literal() {
        let context = context(&[]);

        assert_eq!(render("cost: $ 5, ${ and $", &context, None, &None), "cost: $ 5, ${ and $");
    }

    #[test]
    fn defaults_without_cache_or_response() {
        let context = context(&[]);

        assert_eq!(render("$cache_status, $cache_outcome, $status", &context, None, &None), "na, not cached, none");
    }

    #[test]
    fn response_variables() {
        let context = context(&[]);
        let response = Some(Response::builder().status(404).body(BufferedBody::from_body(&[0u8; 3482])).unwrap());

        assert_eq!(render("$status $body_bytes $body_size", &context, None, &response), "404 3482 3.4 KiB");
    }

    #[test]
    fn sizes_are_binary_with_one_decimal() {
        assert_eq!(human_size(812), "812 B");
        assert_eq!(human_size(1024), "1.0 KiB");
        assert_eq!(human_size(117 * 1024 * 1024), "117.0 MiB");
    }

    #[test]
    fn percent_decoding() {
        assert_eq!(percent_decode("/o/models%2Fb%2Fapac%2Fp.bin?alt=media"), "/o/models/b/apac/p.bin?alt=media");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz%2"), "%zz%2");
    }

    #[test]
    fn request_variables() {
        let mut context = context(&[]);
        let request = Request::builder().method("GET").uri("/o/a%2Fb?x=1").header(HOST, "cache:8080").body(BufferedBody::default()).unwrap();
        set_request_variables(&mut context, &request);

        assert_eq!(render("$method $host $path $path_decoded", &context, Some(&request), &None), "GET cache:8080 /o/a%2Fb?x=1 /o/a/b?x=1");
    }
}

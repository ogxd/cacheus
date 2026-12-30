use serde::{Serialize, Deserialize};
use crate::buffered_body::BufferedBody;
use hyper::{Request, Response};

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(untagged)]
pub enum Condition {
    HeaderExists { header_exists: String },
    PathContains { path_contains: String },
    StatusCodeIs { status_code_is: u16 },
    All { all: Vec<Condition> },
    Any { any: Vec<Condition> },
    Not { not: Box<Condition> },
}

impl Condition {
    pub fn evaluate(&self, request: &Request<BufferedBody>) -> bool {
        match self {
            Condition::HeaderExists { header_exists } => request.headers().contains_key(header_exists),
            Condition::PathContains { path_contains } => contains_wildcard(&request.uri().path_and_query().unwrap().as_str(), path_contains),
            Condition::All { all } => all.iter().all(|c| c.evaluate(request)),
            Condition::Any { any } => any.iter().any(|c| c.evaluate(request)),
            Condition::Not { not } => !not.evaluate(request),
            _ => true,
        }
    }

    pub fn evaluate_with_response(&self, request: &Request<BufferedBody>, response: &Option<Response<BufferedBody>>) -> bool {
        match self {
            Condition::HeaderExists { header_exists } => request.headers().contains_key(header_exists), // Response headers to consider?
            Condition::PathContains { path_contains } => contains_wildcard(&request.uri().path_and_query().unwrap().as_str(), path_contains),
            Condition::StatusCodeIs { status_code_is } => response.as_ref().map_or(false, |resp| resp.status().as_u16() == *status_code_is),
            Condition::All { all } => all.iter().all(|c| c.evaluate_with_response(request, response)),
            Condition::Any { any } => any.iter().any(|c| c.evaluate_with_response(request, response)),
            Condition::Not { not } => !not.evaluate_with_response(request, response),
        }
    }

    /// Evaluates request-time conditions directly on zero-copy `httparse` slices.
    #[inline]
    pub fn evaluate_raw(&self, path_and_query: &str, headers: &[httparse::Header<'_>]) -> bool {
        match self {
            Condition::HeaderExists { header_exists } => headers.iter().any(|h| h.name.eq_ignore_ascii_case(header_exists)),
            Condition::PathContains { path_contains } => contains_wildcard(path_and_query, path_contains),
            Condition::All { all } => all.iter().all(|c| c.evaluate_raw(path_and_query, headers)),
            Condition::Any { any } => any.iter().any(|c| c.evaluate_raw(path_and_query, headers)),
            Condition::Not { not } => !not.evaluate_raw(path_and_query, headers),
            Condition::StatusCodeIs { .. } => true,
        }
    }
}

fn contains_wildcard(text: &str, pattern: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    let (first, rest) = parts.split_first().unwrap();
    let Some((last, middle)) = rest.split_last() else {
        return text == pattern;
    };

    if text.len() < first.len() + last.len() || !text.starts_with(first) || !text.ends_with(last) {
        return false;
    }

    let mut remaining = &text[first.len()..text.len() - last.len()];
    for part in middle.iter().filter(|p| !p.is_empty()) {
        match remaining.find(part) {
            Some(found) => remaining = &remaining[found + part.len()..],
            None => return false,
        }
    }

    true
}

#[cfg(test)]
mod tests
{
    use super::*;

    #[test]
    fn contains_wildcard_test()
    {
        assert!(contains_wildcard("hello world!", "*hello*"));
        assert!(!contains_wildcard("hello world!", "*hello"));
        assert!(contains_wildcard("abcde", "a*e"));
        assert!(!contains_wildcard("abcdf", "a*e"));
        assert!(contains_wildcard("abc", "abc"));
        assert!(contains_wildcard("abc", "*abc*"));
    }

    #[test]
    fn contains_wildcard_leading_star()
    {
        assert!(contains_wildcard("xxaxx", "*a*"));
        assert!(!contains_wildcard("xxbxx", "*a*"));
        assert!(!contains_wildcard("anything", "*latest.json*"));
        assert!(contains_wildcard("/storage/v1/b/x/o/latest.json?alt=media", "*latest.json*"));
        assert!(!contains_wildcard("/storage/v1/b/x/o/models%2Fb%2Fapac%2Fv%2F1%2Fp.bin?alt=media", "*latest.json*"));
    }

    #[test]
    fn contains_wildcard_ordered_parts()
    {
        assert!(contains_wildcard("xaxbx", "*a*b*"));
        assert!(!contains_wildcard("xbxax", "*a*b*"));
        assert!(!contains_wildcard("xaxax", "*a*b*"));
        assert!(contains_wildcard("ab", "a*b"));
        assert!(contains_wildcard("axxb", "a*b"));
        assert!(!contains_wildcard("ba", "a*b"));
        assert!(!contains_wildcard("a", "a*a"));
        assert!(contains_wildcard("abc", "*"));
    }

    #[test]
    fn contains_wildcard_exact()
    {
        assert!(contains_wildcard("abc", "abc"));
        assert!(!contains_wildcard("abcd", "abc"));
        assert!(!contains_wildcard("xabc", "abc"));
    }
}

//! Sealing part of what a program reads: the values at the paths of a JSON document, or what a pattern finds in
//! text, become handles, and the rest comes in as it is.
//!
//! A secret is often one field of something a program also needs to read: a token in a JSON file next to when it
//! expires, a key on one line of a configuration file, the credentials in a command's or an API's answer. A `seal`
//! names where the secrets are, and the host seals them before the VM sees the rest. fetch takes one for a response,
//! fs.read for a file and process.exec for a command's output: the same paths and patterns everywhere.
//!
//! It fails closed. A `seal` the library can't read is an error, never a read without it, and text that isn't what
//! the seal needs (JSON for paths, UTF-8 for a pattern) is withheld, with an error that says nothing of it.

use std::ops::Range;

use psychoscript::HostValue;
use serde_json::Value;
use zeroize::Zeroizing;

use crate::convert::type_error;
use crate::secrets::Secrets;

/// The most a seal reads: what it seals is parsed or searched as a whole.
pub(crate) const MAX_SEALED: usize = 64 * 1024 * 1024;

/// One step of a path into a JSON document: "$.a.b[0].*".
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Step {
    Key(String),
    Index(usize),
    Any,
}

fn parse_path(path: &str) -> Option<Vec<Step>> {
    let mut steps = Vec::new();
    let rest = path.strip_prefix('$')?;
    for part in rest.split('.').skip(1) {
        let (name, indexes) = match part.find('[') {
            Some(at) => part.split_at(at),
            None => (part, ""),
        };
        match name {
            "" if indexes.is_empty() => return None,
            "" => {}
            "*" => steps.push(Step::Any),
            key => steps.push(Step::Key(key.to_owned())),
        }
        for index in indexes.split('[').skip(1) {
            match index.strip_suffix(']')? {
                "*" => steps.push(Step::Any),
                number => steps.push(Step::Index(number.parse().ok()?)),
            }
        }
    }
    Some(steps)
}

/// Seals every value at or under a path. A string is sealed as its text, a number or a boolean as its JSON; null,
/// and the keys of an object, stay.
fn seal_at(value: &mut Value, path: &[Step], secrets: &dyn Secrets) {
    let Some((step, rest)) = path.split_first() else {
        match value {
            Value::String(text) => {
                let secret = Zeroizing::new(std::mem::take(text).into_bytes());
                *text = secrets.seal(secret);
            }
            Value::Number(_) | Value::Bool(_) => {
                let secret = Zeroizing::new(value.to_string().into_bytes());
                *value = Value::String(secrets.seal(secret));
            }
            Value::Array(items) => items
                .iter_mut()
                .for_each(|item| seal_at(item, &[], secrets)),
            Value::Object(map) => map
                .values_mut()
                .for_each(|item| seal_at(item, &[], secrets)),
            Value::Null => {}
        }
        return;
    };
    match (step, value) {
        (Step::Key(key), Value::Object(map)) => {
            if let Some(inner) = map.get_mut(key) {
                seal_at(inner, rest, secrets);
            }
        }
        (Step::Index(index), Value::Array(items)) => {
            if let Some(inner) = items.get_mut(*index) {
                seal_at(inner, rest, secrets);
            }
        }
        (Step::Any, Value::Object(map)) => map
            .values_mut()
            .for_each(|inner| seal_at(inner, rest, secrets)),
        (Step::Any, Value::Array(items)) => items
            .iter_mut()
            .for_each(|inner| seal_at(inner, rest, secrets)),
        _ => {}
    }
}

/// What a match seals: the ranges its groups captured, or the whole match when the pattern has no groups. A group
/// that took no part in the match seals nothing.
fn captured(found: &regress::Match) -> impl Iterator<Item = Range<usize>> + '_ {
    let whole = found.captures.is_empty().then(|| found.range());
    whole
        .into_iter()
        .chain(found.captures.iter().flatten().cloned())
}

/// The ranges in order, those that overlap made one: a group inside another, or a lookaround's group that reaches
/// into another match, is sealed with it.
fn merged(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_by_key(|range| (range.start, std::cmp::Reverse(range.end)));
    let mut out: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match out.last_mut() {
            Some(last) if range.start < last.end => last.end = last.end.max(range.end),
            _ => out.push(range),
        }
    }
    out
}

/// Why text can't be sealed. It says nothing of the text: not even where it stops being JSON, which could be inside a
/// secret.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Unsealable {
    /// Paths were asked for, and the text is not JSON.
    NotJson,
    /// A pattern was asked for, and the bytes are not UTF-8 text.
    NotText,
    /// The text is longer than [`MAX_SEALED`].
    TooLarge,
}

impl Unsealable {
    /// The error's message, for "what" was read: "the response", a file's path.
    pub(crate) fn message(&self, what: &str) -> String {
        match self {
            Unsealable::NotJson => format!("{what} is not JSON, so its paths can't be sealed"),
            Unsealable::NotText => format!("{what} is not UTF-8 text, so a pattern can't seal it"),
            Unsealable::TooLarge => format!(
                "{what} is larger than {} MiB, so it can't be sealed",
                MAX_SEALED / 1024 / 1024
            ),
        }
    }
}

/// Where the secrets of what a program reads are.
#[derive(Debug, Clone)]
pub(crate) enum Seal {
    /// The values at or under each path of a JSON document: "$.token", "$.items[*].secret".
    Paths(Vec<Vec<Step>>),
    /// What each match of a pattern captures in text: its groups, or the whole match when it has none.
    Pattern(regress::Regex),
}

impl Seal {
    /// The `seal` option, when the program gave one (`field` makes undefined and null no option): a list of paths,
    /// or a RegExp. Anything else is an error, a labeled value too, so a seal the library can't read never lets
    /// the text through without it.
    pub(crate) fn of(value: Option<&HostValue>) -> Result<Option<Seal>, HostValue> {
        let refused =
            || type_error("seal is a list of JSON paths, such as [\"$.token\"], or a RegExp");
        match value {
            None => Ok(None),
            Some(HostValue::Array(items)) => {
                let mut paths = Vec::with_capacity(items.len());
                for item in items {
                    let Some(HostValue::String(path)) = item else {
                        return Err(refused());
                    };
                    let path = path.to_string_lossy();
                    paths.push(parse_path(&path).ok_or_else(|| {
                        type_error(format!(
                            "{path:?} is not a path such as $.a.b[0] or $.items[*].secret"
                        ))
                    })?);
                }
                Ok(Some(Seal::Paths(paths)))
            }
            // The flags that say how to match; "g", "y" and "d" say nothing here, as every match is sealed.
            Some(HostValue::RegExp { source, flags }) => {
                regress::Regex::with_flags(&source.to_string_lossy(), flags.as_str())
                    .map(|pattern| Some(Seal::Pattern(pattern)))
                    .map_err(|error| type_error(format!("the pattern can't seal: {error}")))
            }
            Some(_) => Err(refused()),
        }
    }

    /// The text with its secrets sealed. For paths it is the JSON document written again, with a handle in place of
    /// each value sealed. For a pattern it is the text with a handle in place of each capture, and the rest as it
    /// was. Text of nothing but whitespace holds nothing to seal and comes back as it is.
    pub(crate) fn apply(&self, data: &[u8], secrets: &dyn Secrets) -> Result<String, Unsealable> {
        if data.len() > MAX_SEALED {
            return Err(Unsealable::TooLarge);
        }
        match self {
            Seal::Paths(paths) => {
                if data.iter().all(u8::is_ascii_whitespace) {
                    return String::from_utf8(data.to_vec()).map_err(|_| Unsealable::NotText);
                }
                let mut document: Value =
                    serde_json::from_slice(data).map_err(|_| Unsealable::NotJson)?;
                for path in paths {
                    seal_at(&mut document, path, secrets);
                }
                Ok(document.to_string())
            }
            Seal::Pattern(pattern) => {
                let text = std::str::from_utf8(data).map_err(|_| Unsealable::NotText)?;
                let ranges = merged(
                    pattern
                        .find_iter(text)
                        .flat_map(|found| captured(&found).collect::<Vec<_>>())
                        .collect(),
                );
                let mut out = Vec::with_capacity(data.len());
                let mut at = 0;
                for range in ranges {
                    out.extend_from_slice(&data[at..range.start]);
                    let secret = Zeroizing::new(data[range.clone()].to_vec());
                    out.extend_from_slice(secrets.seal(secret).as_bytes());
                    at = range.end;
                }
                out.extend_from_slice(&data[at..]);
                String::from_utf8(out).map_err(|_| Unsealable::NotText)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::MemorySecrets;

    #[test]
    fn a_path_names_keys_indexes_and_wildcards() {
        assert_eq!(
            parse_path("$.a.b[0].*"),
            Some(vec![
                Step::Key("a".to_owned()),
                Step::Key("b".to_owned()),
                Step::Index(0),
                Step::Any
            ])
        );
        assert_eq!(parse_path("$"), Some(Vec::new()));
        assert_eq!(
            parse_path("$.items[*].secret").map(|steps| steps.len()),
            Some(3)
        );
        assert_eq!(parse_path("a.b"), None);
        assert_eq!(parse_path("$.a[x]"), None);
    }

    #[test]
    fn sealing_replaces_every_value_under_a_path_and_nothing_else() {
        let secrets = MemorySecrets::new();
        let mut document: Value = serde_json::from_str(
            r#"{"id":"we_1","secret":"whsec_abc","keys":[{"value":"k1","n":1},{"value":"k2","n":2}],"fields":{"a":"x","b":{"c":"y"}},"pin":4711,"on":true,"none":null}"#,
        )
        .unwrap();
        for path in [
            "$.secret",
            "$.keys[*].value",
            "$.fields",
            "$.pin",
            "$.on",
            "$.none",
        ] {
            seal_at(&mut document, &parse_path(path).unwrap(), &secrets);
        }
        let text = document.to_string();
        for plain in ["whsec_abc", "k1", "k2", "\"x\"", "\"y\"", "4711", "true"] {
            assert!(!text.contains(plain), "{plain} is still in {text}");
        }
        assert_eq!(document["id"], "we_1");
        assert_eq!(document["keys"][1]["n"], 2);
        assert_eq!(document["none"], Value::Null);
        let reveal = |value: &Value| {
            secrets
                .reveal(value.as_str().unwrap().as_bytes())
                .unwrap()
                .bytes
                .to_vec()
        };
        assert_eq!(reveal(&document["secret"]), b"whsec_abc");
        // A number or a boolean is sealed as its JSON.
        assert_eq!(reveal(&document["pin"]), b"4711");
        assert_eq!(reveal(&document["on"]), b"true");
    }

    fn pattern(source: &str, flags: &str) -> Seal {
        Seal::of(Some(&HostValue::RegExp {
            source: source.into(),
            flags: flags.to_owned(),
        }))
        .unwrap()
        .unwrap()
    }

    #[test]
    fn a_pattern_seals_what_its_groups_capture_or_its_whole_match() {
        let secrets = MemorySecrets::new();
        let text = "[default]\naws_access_key_id = AKIDEXAMPLE\naws_secret_access_key = wJalr/K7MDENG\n\n[other]\naws_secret_access_key=second+key\n";
        let sealed = pattern(r"^aws_secret_access_key\s*=\s*(.+)$", "m")
            .apply(text.as_bytes(), &secrets)
            .unwrap();
        assert!(!sealed.contains("wJalr/K7MDENG") && !sealed.contains("second+key"));
        assert!(
            sealed.contains("aws_access_key_id = AKIDEXAMPLE\naws_secret_access_key = __secret_")
        );
        let handles: Vec<&str> = sealed
            .lines()
            .filter_map(|line| line.split_once('=').map(|(_, value)| value.trim()))
            .filter(|value| value.starts_with("__secret_"))
            .collect();
        let revealed: Vec<Vec<u8>> = handles
            .iter()
            .map(|handle| secrets.reveal(handle.as_bytes()).unwrap().bytes.to_vec())
            .collect();
        assert_eq!(
            revealed,
            [b"wJalr/K7MDENG".to_vec(), b"second+key".to_vec()]
        );
        // Without groups the whole match is sealed; a group inside another is sealed with it, once.
        let whole = pattern(r"sk_live_\w+", "")
            .apply(b"key: sk_live_abc, again sk_live_def.", &secrets)
            .unwrap();
        assert!(!whole.contains("sk_live"), "{whole}");
        assert_eq!(whole.matches("__secret_").count(), 2);
        let nested = pattern(r"token=((\w+)-(\w+))", "")
            .apply(b"token=abc-def;", &secrets)
            .unwrap();
        assert_eq!(nested.matches("__secret_").count(), 1);
        let (_, handle) = nested.split_once('=').unwrap();
        assert_eq!(
            secrets
                .reveal(handle.trim_end_matches(';').as_bytes())
                .unwrap()
                .bytes
                .as_slice(),
            b"abc-def"
        );
        // A lookbehind's group reaches back before its match, and is sealed all the same.
        let behind = pattern(r"(?<=pw:(\w+))!", "")
            .apply(b"pw:hunter2!", &secrets)
            .unwrap();
        assert!(!behind.contains("hunter2"), "{behind}");
        // A pattern that finds nothing changes nothing.
        let none = pattern(r"password=(\S+)", "i")
            .apply(b"nothing here", &secrets)
            .unwrap();
        assert_eq!(none, "nothing here");
    }

    #[test]
    fn what_a_seal_cannot_read_is_withheld() {
        let secrets = MemorySecrets::new();
        let paths = Seal::of(Some(&HostValue::array([HostValue::from("$.token")])))
            .unwrap()
            .unwrap();
        assert_eq!(
            paths.apply(b"token = abc\n", &secrets),
            Err(Unsealable::NotJson)
        );
        assert_eq!(
            pattern(r"(x)", "").apply(b"x\xff", &secrets),
            Err(Unsealable::NotText)
        );
        assert_eq!(paths.apply(b" \n\t", &secrets).unwrap(), " \n\t");
        // Where it stops being JSON could be inside a secret: the error doesn't say.
        let bad = b"{\"token\": \"abc\x01def\"}";
        assert_eq!(paths.apply(bad, &secrets), Err(Unsealable::NotJson));
        assert_eq!(
            Unsealable::NotJson.message("token.json"),
            "token.json is not JSON, so its paths can't be sealed"
        );
        // A seal the library can't read is an error, never no seal.
        for value in [
            HostValue::from("$.token"),
            HostValue::Bool(true),
            HostValue::array([HostValue::from("$.a"), HostValue::from(1.0)]),
            HostValue::Array(vec![None]),
            HostValue::object([("pattern", HostValue::from("x=(.*)"))]),
        ] {
            assert!(Seal::of(Some(&value)).is_err(), "{value:?}");
        }
        assert!(Seal::of(None).unwrap().is_none());
        assert!(
            Seal::of(Some(&HostValue::array([HostValue::from("token")]))).is_err(),
            "a path starts at $"
        );
    }
}
